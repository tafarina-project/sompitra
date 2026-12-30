//! Signature AWS version 4, portée par l'en-tête `Authorization`. Les liens signés et les corps signés
//! par morceaux ne sont pas acceptés (`NotImplemented`).

use hmac::{Hmac, Mac};
use hyper::HeaderMap;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::hex;

/// Écart toléré entre l'horloge du client et celle du serveur, en secondes (comme S3).
const MAX_SKEW: i64 = 15 * 60;

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum AuthError {
    /// Aucune signature.
    Missing,
    /// Signature portée par l'adresse, comme dans un lien signé.
    Link,
    /// Signature d'une autre forme, ou en-tête incomplet.
    Malformed,
    /// Clé d'accès inconnue.
    UnknownKey,
    /// Date trop éloignée de l'horloge du serveur.
    Skewed,
    /// Empreinte du corps absente ou d'une forme non prise en charge.
    BodyHash,
    /// La signature ne correspond pas.
    Mismatch,
}

pub struct Verifier<'a> {
    pub region: &'a str,
    pub access_key: &'a str,
    pub secret_key: &'a str,
}

fn hmac(key: &[u8], data: &str) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepte toute longueur de clé");
    mac.update(data.as_bytes());
    mac.finalize().into_bytes().into()
}

/// Encodage des URI demandé par la signature : tout sauf les caractères non réservés, et `/` dans un chemin.
fn encode(raw: &[u8], keep_slash: bool) -> String {
    use std::fmt::Write;
    raw.iter().fold(String::with_capacity(raw.len()), |mut out, &b| {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) || (keep_slash && b == b'/') {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
        out
    })
}

/// Décode les `%XX`. Rien si une séquence est mal formée.
pub fn percent_decode(raw: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(raw.len());
    let mut bytes = raw.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let (h, l) = (bytes.next()?, bytes.next()?);
            out.push(((h as char).to_digit(16)? * 16 + (l as char).to_digit(16)?) as u8);
        } else {
            out.push(b);
        }
    }
    Some(out)
}

fn canonical_query(query: &str) -> Option<String> {
    let mut pairs = Vec::new();
    for part in query.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = part.split_once('=').unwrap_or((part, ""));
        pairs.push((encode(&percent_decode(k)?, false), encode(&percent_decode(v)?, false)));
    }
    pairs.sort();
    Some(pairs.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&"))
}

/// Secondes depuis 1970 d'une date `AAAAMMJJTHHMMSSZ`.
fn parse_date(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() != 16 || b[8] != b'T' || b[15] != b'Z' {
        return None;
    }
    let n = |from: usize, to: usize| -> Option<i64> {
        b[from..to].iter().try_fold(0i64, |acc, d| d.is_ascii_digit().then(|| acc * 10 + i64::from(d - b'0')))
    };
    let (y, m, d, h, mi, sec) = (n(0, 4)?, n(4, 6)?, n(6, 8)?, n(9, 11)?, n(11, 13)?, n(13, 15)?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || h > 23 || mi > 59 || sec > 60 {
        return None;
    }
    // Jours depuis 1970 dans le calendrier grégorien, l'année commençant en mars.
    let y = if m <= 2 { y - 1 } else { y };
    let (era, yoe) = (y.div_euclid(400), y.rem_euclid(400));
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    Some(days * 86_400 + h * 3600 + mi * 60 + sec)
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut all = headers.get_all(name).iter();
    let one = all.next()?.to_str().ok()?;
    // Un en-tête de signature répété est ambigu : refusé.
    all.next().is_none().then(|| one.trim())
}

impl Verifier<'_> {
    /// Vérifie la signature et rend l'empreinte SHA-256 que le client annonce pour le corps, ou `None` s'il
    /// déclare ne pas l'avoir signé (`UNSIGNED-PAYLOAD`) : à refuser pour toute requête dont le corps compte.
    /// `path` et `query` sont ceux de la requête, tels que reçus ; `now` en secondes depuis 1970.
    pub fn verify(
        &self,
        method: &str,
        path: &str,
        query: &str,
        headers: &HeaderMap,
        now: i64,
    ) -> Result<Option<[u8; 32]>, AuthError> {
        if !headers.contains_key("authorization") {
            let link = query.split('&').any(|p| p.starts_with("X-Amz-Signature="));
            return Err(if link { AuthError::Link } else { AuthError::Missing });
        }
        let auth = header(headers, "authorization").ok_or(AuthError::Malformed)?;
        let rest = auth.strip_prefix("AWS4-HMAC-SHA256").ok_or(AuthError::Malformed)?;
        let (mut credential, mut signed, mut signature) = (None, None, None);
        for part in rest.split(',') {
            match part.trim().split_once('=') {
                Some(("Credential", v)) => credential = Some(v),
                Some(("SignedHeaders", v)) => signed = Some(v),
                Some(("Signature", v)) => signature = Some(v),
                _ => return Err(AuthError::Malformed),
            }
        }
        let (credential, signed, signature) = match (credential, signed, signature) {
            (Some(c), Some(h), Some(s)) => (c, h, s),
            _ => return Err(AuthError::Malformed),
        };

        let (key, scope) = credential.split_once('/').ok_or(AuthError::Malformed)?;
        if key != self.access_key {
            return Err(AuthError::UnknownKey);
        }
        let date = header(headers, "x-amz-date").ok_or(AuthError::Malformed)?;
        let when = parse_date(date).ok_or(AuthError::Malformed)?;
        let day = &date[..8];
        if scope != format!("{day}/{}/s3/aws4_request", self.region) {
            return Err(AuthError::Malformed);
        }
        if (when - now).abs() > MAX_SKEW {
            return Err(AuthError::Skewed);
        }

        // L'hôte et tous les en-têtes x-amz-* doivent être signés : un intermédiaire ne peut pas en ajouter.
        let names: Vec<&str> = signed.split(';').collect();
        // Triés et sans doublon, comme le demande AWS. Un nom répété recopierait sa valeur à chaque fois :
        // une petite requête, même mal signée, prendrait des centaines de Mo.
        if !names.is_sorted_by(|a, b| a < b) {
            return Err(AuthError::Malformed);
        }
        let covered = |name: &str| names.contains(&name);
        if !covered("host") || headers.keys().any(|k| k.as_str().starts_with("x-amz-") && !covered(k.as_str())) {
            return Err(AuthError::Malformed);
        }
        let body_hash = header(headers, "x-amz-content-sha256").ok_or(AuthError::BodyHash)?;
        let body = match body_hash {
            "UNSIGNED-PAYLOAD" => None,
            hash => Some(parse_sha256(hash).ok_or(AuthError::BodyHash)?),
        };

        let mut canonical_headers = String::new();
        for name in &names {
            let mut values = Vec::new();
            for v in headers.get_all(*name) {
                values.push(v.to_str().map_err(|_| AuthError::Malformed)?.split_whitespace().collect::<Vec<_>>().join(" "));
            }
            if values.is_empty() {
                return Err(AuthError::Malformed);
            }
            canonical_headers.push_str(&format!("{name}:{}\n", values.join(",")));
        }
        let path = encode(&percent_decode(path).ok_or(AuthError::Malformed)?, true);
        let query = canonical_query(query).ok_or(AuthError::Malformed)?;
        let request = format!("{method}\n{path}\n{query}\n{canonical_headers}\n{signed}\n{body_hash}");
        let to_sign = format!("AWS4-HMAC-SHA256\n{date}\n{scope}\n{}", hex(&Sha256::digest(request.as_bytes())));

        let mut signing = hmac(format!("AWS4{}", self.secret_key).as_bytes(), day);
        for step in [self.region, "s3", "aws4_request"] {
            signing = hmac(&signing, step);
        }
        let expected = hex(&hmac(&signing, &to_sign));
        if bool::from(expected.as_bytes().ct_eq(signature.as_bytes())) { Ok(body) } else { Err(AuthError::Mismatch) }
    }
}

fn parse_sha256(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Exemples publiés par AWS : « Signature Calculations for the Authorization Header », Amazon S3.
    const V: Verifier = Verifier {
        region: "us-east-1",
        access_key: "AKIAIOSFODNN7EXAMPLE",
        secret_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
    };
    const EMPTY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    const NOW: i64 = 1_369_353_600;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.append(*k, v.parse().unwrap());
        }
        h
    }

    fn get_object(signature: &str) -> HeaderMap {
        headers(&[
            ("host", "examplebucket.s3.amazonaws.com"),
            ("range", "bytes=0-9"),
            ("x-amz-content-sha256", EMPTY),
            ("x-amz-date", "20130524T000000Z"),
            (
                "authorization",
                &format!(
                    "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request,SignedHeaders=host;range;x-amz-content-sha256;x-amz-date,Signature={signature}"
                ),
            ),
        ])
    }

    const GET_SIGNATURE: &str = "f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41";

    #[test]
    fn exemple_aws_lecture() {
        assert!(V.verify("GET", "/test.txt", "", &get_object(GET_SIGNATURE), NOW).is_ok());
    }

    #[test]
    fn exemple_aws_depot() {
        let body = "44ce7dd67c959e0d3524ffac1771dfbba87d2b6b4b4e99e42034a8b803f8b072";
        let h = headers(&[
            ("host", "examplebucket.s3.amazonaws.com"),
            ("date", "Fri, 24 May 2013 00:00:00 GMT"),
            ("x-amz-date", "20130524T000000Z"),
            ("x-amz-storage-class", "REDUCED_REDUNDANCY"),
            ("x-amz-content-sha256", body),
            (
                "authorization",
                "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request,SignedHeaders=date;host;x-amz-content-sha256;x-amz-date;x-amz-storage-class,Signature=98ad721746da40c64f1a55b78f14c238d841ea1380cd77a1b5971af0ece108bd",
            ),
        ]);
        // Le même chemin, écrit avec ou sans encodage, donne la même signature.
        for path in ["/test$file.text", "/test%24file.text"] {
            assert_eq!(hex(&V.verify("PUT", path, "", &h, NOW).unwrap().unwrap()), body);
        }
    }

    #[test]
    fn exemple_aws_requete_avec_parametres() {
        let h = headers(&[
            ("host", "examplebucket.s3.amazonaws.com"),
            ("x-amz-content-sha256", EMPTY),
            ("x-amz-date", "20130524T000000Z"),
            (
                "authorization",
                "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request,SignedHeaders=host;x-amz-content-sha256;x-amz-date,Signature=34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7",
            ),
        ]);
        assert!(V.verify("GET", "/", "prefix=J&max-keys=2", &h, NOW).is_ok());
    }

    #[test]
    fn toute_alteration_est_refusee() {
        let h = get_object(GET_SIGNATURE);
        assert_eq!(V.verify("DELETE", "/test.txt", "", &h, NOW), Err(AuthError::Mismatch));
        assert_eq!(V.verify("GET", "/autre.txt", "", &h, NOW), Err(AuthError::Mismatch));
        assert_eq!(V.verify("GET", "/test.txt", "acl", &h, NOW), Err(AuthError::Mismatch));
        assert_eq!(V.verify("GET", "/test.txt", "", &get_object(EMPTY), NOW), Err(AuthError::Mismatch));
        assert_eq!(V.verify("GET", "/test.txt", "", &get_object(""), NOW), Err(AuthError::Mismatch));
        let mut autre = h.clone();
        autre.insert("range", "bytes=0-99".parse().unwrap());
        assert_eq!(V.verify("GET", "/test.txt", "", &autre, NOW), Err(AuthError::Mismatch));
    }

    #[test]
    fn requete_rejouee_trop_tard_refusee() {
        let h = get_object(GET_SIGNATURE);
        assert!(V.verify("GET", "/test.txt", "", &h, NOW + MAX_SKEW).is_ok());
        assert_eq!(V.verify("GET", "/test.txt", "", &h, NOW + MAX_SKEW + 1), Err(AuthError::Skewed));
        assert_eq!(V.verify("GET", "/test.txt", "", &h, NOW - MAX_SKEW - 1), Err(AuthError::Skewed));
    }

    #[test]
    fn signature_absente_ou_incomplete() {
        assert_eq!(V.verify("GET", "/", "", &HeaderMap::new(), NOW), Err(AuthError::Missing));
        assert_eq!(V.verify("GET", "/", "a=b&X-Amz-Signature=00", &HeaderMap::new(), NOW), Err(AuthError::Link));
        for bad in ["Basic YTpi", "AWS4-HMAC-SHA256 ", "AWS4-HMAC-SHA256 Credential=a,Signature=b", "AWS4-HMAC-SHA256 x"] {
            assert_eq!(V.verify("GET", "/", "", &headers(&[("authorization", bad)]), NOW), Err(AuthError::Malformed), "{bad}");
        }
        let mut ajout = get_object(GET_SIGNATURE);
        ajout.insert("x-amz-copy-source", "/a/b".parse().unwrap());
        assert_eq!(V.verify("GET", "/test.txt", "", &ajout, NOW), Err(AuthError::Malformed));
        let mut non_signe = get_object(GET_SIGNATURE);
        non_signe.insert("x-amz-content-sha256", "STREAMING-UNSIGNED-PAYLOAD-TRAILER".parse().unwrap());
        assert_eq!(V.verify("GET", "/test.txt", "", &non_signe, NOW), Err(AuthError::BodyHash));
        // Renoncer à signer le corps change la signature : un intermédiaire ne peut pas le faire à la place du client.
        non_signe.insert("x-amz-content-sha256", "UNSIGNED-PAYLOAD".parse().unwrap());
        assert_eq!(V.verify("GET", "/test.txt", "", &non_signe, NOW), Err(AuthError::Mismatch));
        for noms in ["host;host;range;x-amz-content-sha256;x-amz-date", "range;host;x-amz-content-sha256;x-amz-date"] {
            let mut h = get_object(GET_SIGNATURE);
            let auth = h["authorization"].to_str().unwrap().replace("host;range;x-amz-content-sha256;x-amz-date", noms);
            h.insert("authorization", auth.parse().unwrap());
            assert_eq!(V.verify("GET", "/test.txt", "", &h, NOW), Err(AuthError::Malformed), "{noms}");
        }
        let autre = Verifier { access_key: "autre", ..V };
        assert_eq!(autre.verify("GET", "/test.txt", "", &get_object(GET_SIGNATURE), NOW), Err(AuthError::UnknownKey));
    }

    #[test]
    fn dates() {
        assert_eq!(parse_date("19700101T000000Z"), Some(0));
        assert_eq!(parse_date("20130524T000000Z"), Some(NOW));
        assert_eq!(parse_date("20240229T235959Z"), Some(1_709_251_199));
        for bad in ["", "20130524T000000", "20131324T000000Z", "2013é524T00000Z", "+0130524T000000Z"] {
            assert_eq!(parse_date(bad), None, "{bad}");
        }
    }

    #[test]
    fn decodage_des_chemins() {
        assert_eq!(percent_decode("a%20b%C3%A9").unwrap(), "a bé".as_bytes());
        assert!(percent_decode("a%2").is_none());
        assert!(percent_decode("a%zz").is_none());
    }
}

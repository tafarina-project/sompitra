//! Réglages, lus dans l'environnement au démarrage. Un réglage absent ou douteux arrête le service.

use std::net::SocketAddr;
use std::path::PathBuf;

pub struct Config {
    pub listen: SocketAddr,
    pub data: PathBuf,
    pub region: String,
    pub bucket: String,
    pub access_key: String,
    pub secret_key: String,
    pub max_object: u64,
    /// Adresse du rapport. Sans elle, il n'est servi nulle part.
    pub report: Option<SocketAddr>,
    /// Heures entre deux relectures de tous les objets. Zéro : jamais.
    pub check_hours: u64,
    /// Jours pendant lesquels un objet déposé ne peut être ni supprimé ni remplacé. Zéro : aucun.
    pub keep_days: u64,
}

/// Toutes les adresses IPv4 : `[::]:3900` pour écouter aussi en IPv6.
pub const DEFAULT_LISTEN: &str = "0.0.0.0:3900";

/// Longueur minimale de la clé secrète : `openssl rand -hex 32` en donne 64.
const MIN_SECRET: usize = 32;

pub type Env<'a> = &'a dyn Fn(&str) -> Option<String>;

/// L'environnement du programme. Un réglage illisible arrête tout : le croire absent ferait prendre le défaut.
pub fn env(name: &str) -> Option<String> {
    std::env::var_os(name).map(|v| {
        v.into_string().unwrap_or_else(|_| {
            eprintln!("{name} : texte UTF-8 attendu");
            std::process::exit(1)
        })
    })
}

/// Un réglage, sans les blancs qui l'entourent. Vide, il vaut absent.
fn value(get: Env, name: &str) -> Option<String> {
    get(name).map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

/// Dossier des objets. Le service et les commandes le lisent de la même façon : sinon, une commande pourrait
/// travailler dans un autre dossier.
pub fn data(get: Env) -> PathBuf {
    value(get, "SOMPITRA_DATA").unwrap_or_else(|| "/data".into()).into()
}

/// Durée de garde, en jours. Lue aussi par `sompitra import`.
pub fn keep_days(get: Env) -> Result<u64, String> {
    let days = value(get, "SOMPITRA_KEEP_DAYS").unwrap_or_else(|| "0".into());
    days.parse().ok().filter(|d| *d <= 36_500).ok_or_else(|| format!("SOMPITRA_KEEP_DAYS « {days} » : de 0 à 36500"))
}

/// Adresse d'écoute.
pub fn listen(get: Env) -> Result<SocketAddr, String> {
    let listen = value(get, "SOMPITRA_LISTEN").unwrap_or_else(|| DEFAULT_LISTEN.into());
    listen.parse().map_err(|_| format!("SOMPITRA_LISTEN « {listen} » : adresse:port attendu"))
}

impl Config {
    pub fn read(get: Env) -> Result<Self, String> {
        let value = |name: &str| value(get, name);
        let or = |name: &str, default: &str| value(name).unwrap_or_else(|| default.to_owned());

        let access_key = value("SOMPITRA_ACCESS_KEY").ok_or("SOMPITRA_ACCESS_KEY est obligatoire")?;
        if access_key.contains(['/', ',', ' ']) {
            return Err("SOMPITRA_ACCESS_KEY ne peut contenir ni espace, ni virgule, ni barre oblique".into());
        }
        let secret_key = match (value("SOMPITRA_SECRET_KEY"), value("SOMPITRA_SECRET_KEY_FILE")) {
            (Some(key), None) => key,
            (None, Some(path)) => std::fs::read_to_string(&path)
                .map_err(|e| format!("SOMPITRA_SECRET_KEY_FILE illisible ({path}) : {e}"))?
                .trim()
                .to_owned(),
            (Some(_), Some(_)) => return Err("donner SOMPITRA_SECRET_KEY ou SOMPITRA_SECRET_KEY_FILE, pas les deux".into()),
            (None, None) => return Err("SOMPITRA_SECRET_KEY ou SOMPITRA_SECRET_KEY_FILE est obligatoire".into()),
        };
        if secret_key.len() < MIN_SECRET {
            return Err(format!("clé secrète trop courte : {MIN_SECRET} caractères au moins (openssl rand -hex 32)"));
        }
        let bucket = or("SOMPITRA_BUCKET", "tafarina");
        if !valid_bucket(&bucket) {
            return Err(format!("SOMPITRA_BUCKET « {bucket} » : de 3 à 63 minuscules, chiffres ou tirets"));
        }
        let max = or("SOMPITRA_MAX_OBJECT_MB", "100");
        let report = value("SOMPITRA_REPORT_LISTEN");
        let hours = or("SOMPITRA_CHECK_HOURS", "0");
        Ok(Self {
            listen: listen(get)?,
            data: data(get),
            region: or("SOMPITRA_REGION", "us-east-1"),
            bucket,
            access_key,
            secret_key,
            max_object: max
                .parse::<u64>()
                .ok()
                .filter(|m| (1..=5120).contains(m))
                .ok_or_else(|| format!("SOMPITRA_MAX_OBJECT_MB « {max} » : de 1 à 5120"))?
                * 1024
                * 1024,
            report: report
                .map(|r| r.parse().map_err(|_| format!("SOMPITRA_REPORT_LISTEN « {r} » : adresse:port attendu")))
                .transpose()?,
            check_hours: hours
                .parse::<u64>()
                .ok()
                .filter(|h| *h <= 8760)
                .ok_or_else(|| format!("SOMPITRA_CHECK_HOURS « {hours} » : de 0 à 8760"))?,
            keep_days: keep_days(get)?,
        })
    }
}

fn valid_bucket(name: &str) -> bool {
    (3..=63).contains(&name.len())
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(pairs: &[(&str, &str)]) -> Result<Config, String> {
        Config::read(&|name| pairs.iter().find(|(k, _)| *k == name).map(|(_, v)| (*v).to_owned()))
    }

    const SECRET: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn defauts_adaptes_a_tafarina() {
        let c = read(&[("SOMPITRA_ACCESS_KEY", "tafarina"), ("SOMPITRA_SECRET_KEY", SECRET)]).unwrap();
        assert_eq!((c.bucket.as_str(), c.region.as_str(), c.max_object), ("tafarina", "us-east-1", 100 << 20));
        assert_eq!(c.listen.port(), 3900);
    }

    #[test]
    fn blancs_retires_et_vide_vaut_absent() {
        let get = |v: &'static str| move |_: &str| Some(v.to_owned());
        assert_eq!((data(&get("/d\r\n")), data(&get(""))), ("/d".into(), "/data".into()));
        assert_eq!(listen(&get("127.0.0.1:1\r")).unwrap().port(), 1);
        assert_eq!(listen(&get(" ")).unwrap().port(), 3900);
    }

    #[test]
    fn refuse_de_demarrer_sans_cle_solide() {
        assert!(read(&[]).is_err());
        assert!(read(&[("SOMPITRA_ACCESS_KEY", "a")]).is_err());
        assert!(read(&[("SOMPITRA_ACCESS_KEY", "a"), ("SOMPITRA_SECRET_KEY", "courte")]).is_err());
        assert!(read(&[("SOMPITRA_ACCESS_KEY", "a/b"), ("SOMPITRA_SECRET_KEY", SECRET)]).is_err());
    }

    #[test]
    fn refuse_un_reglage_douteux() {
        for (name, bad) in [
            ("SOMPITRA_BUCKET", "pj"),
            ("SOMPITRA_BUCKET", "../etc"),
            ("SOMPITRA_LISTEN", "3900"),
            ("SOMPITRA_MAX_OBJECT_MB", "0"),
            ("SOMPITRA_MAX_OBJECT_MB", "beaucoup"),
            ("SOMPITRA_REPORT_LISTEN", "9100"),
            ("SOMPITRA_CHECK_HOURS", "-1"),
            ("SOMPITRA_KEEP_DAYS", "-1"),
            ("SOMPITRA_KEEP_DAYS", "30 jours"),
        ] {
            assert!(read(&[("SOMPITRA_ACCESS_KEY", "a"), ("SOMPITRA_SECRET_KEY", SECRET), (name, bad)]).is_err(), "{name}={bad}");
        }
    }

    #[test]
    fn cle_secrete_lue_dans_un_fichier() {
        let f = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(f.path(), format!("{SECRET}\n")).unwrap();
        let path = f.path().to_str().unwrap();
        let c = read(&[("SOMPITRA_ACCESS_KEY", "a"), ("SOMPITRA_SECRET_KEY_FILE", path)]).unwrap();
        assert_eq!(c.secret_key, SECRET);
    }
}

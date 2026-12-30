"""Petit client S3 signé des essais. Bibliothèque standard seulement."""
import datetime
import hashlib
import hmac
import http.client

PORT = 13977
CLE, SECRET = "essai", "0123456789abcdef" * 4


def signer(methode, chemin, corps=b"", empreinte=None, instant=None, en_plus=None):
    def h(cle, texte):
        return hmac.new(cle, texte.encode(), hashlib.sha256).digest()

    date = (instant or datetime.datetime.now(datetime.timezone.utc)).strftime("%Y%m%dT%H%M%SZ")
    empreinte = empreinte or hashlib.sha256(corps).hexdigest()
    hote = f"127.0.0.1:{PORT}"
    signes = {"host": hote, "x-amz-content-sha256": empreinte, "x-amz-date": date, **(en_plus or {})}
    noms = ";".join(sorted(signes))
    lignes = "".join(f"{nom}:{signes[nom]}\n" for nom in sorted(signes))
    canonique = f"{methode}\n{chemin}\n\n{lignes}\n{noms}\n{empreinte}"
    portee = f"{date[:8]}/us-east-1/s3/aws4_request"
    cle = b"AWS4" + SECRET.encode()
    for etape in (date[:8], "us-east-1", "s3", "aws4_request"):
        cle = h(cle, etape)
    a_signer = f"AWS4-HMAC-SHA256\n{date}\n{portee}\n{hashlib.sha256(canonique.encode()).hexdigest()}"
    signature = hmac.new(cle, a_signer.encode(), hashlib.sha256).hexdigest()
    return {
        "Host": hote, "x-amz-date": date, "x-amz-content-sha256": empreinte,
        "Authorization": f"AWS4-HMAC-SHA256 Credential={CLE}/{portee}, SignedHeaders={noms}, Signature={signature}",
    }


def demander(methode, chemin, corps=b"", entetes=None, **signature):
    # Comme les vrais clients, signer tout en-tête x-amz-* ajouté : sans cela, il est refusé pour cette seule raison.
    ajoutes = {n: v for n, v in (entetes or {}).items() if n.startswith("x-amz-") and n not in ("x-amz-date", "x-amz-content-sha256")}
    c = http.client.HTTPConnection("127.0.0.1", PORT, timeout=10)
    try:
        c.request(methode, chemin, corps if methode == "PUT" else None, {**signer(methode, chemin, corps, en_plus=ajoutes, **signature), **(entetes or {})})
        r = c.getresponse()
        return r.status, r.read()
    finally:
        c.close()

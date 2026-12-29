"""Requêtes hostiles et arrêts brutaux, contre le programme lui-même. Bibliothèque standard seulement.

    python3 essais/robustesse.py target/release/sompitra
"""
import datetime
import hashlib
import hmac
import http.client
import os
import pathlib
import random
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time

BINAIRE = str(pathlib.Path(sys.argv[1]).resolve())
PORT = 13977
CLE, SECRET = "essai", "0123456789abcdef" * 4


def signer(methode, chemin, corps=b"", empreinte=None, instant=None):
    def h(cle, texte):
        return hmac.new(cle, texte.encode(), hashlib.sha256).digest()

    date = (instant or datetime.datetime.now(datetime.timezone.utc)).strftime("%Y%m%dT%H%M%SZ")
    empreinte = empreinte or hashlib.sha256(corps).hexdigest()
    hote = f"127.0.0.1:{PORT}"
    noms = "host;x-amz-content-sha256;x-amz-date"
    canonique = f"{methode}\n{chemin}\n\nhost:{hote}\nx-amz-content-sha256:{empreinte}\nx-amz-date:{date}\n\n{noms}\n{empreinte}"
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
    c = http.client.HTTPConnection("127.0.0.1", PORT, timeout=10)
    try:
        c.request(methode, chemin, corps if methode == "PUT" else None, {**signer(methode, chemin, corps, **signature), **(entetes or {})})
        r = c.getresponse()
        return r.status, r.read()
    finally:
        c.close()


def brut(texte, lire=True):
    with socket.create_connection(("127.0.0.1", PORT), timeout=5) as s:
        s.sendall(texte)
        return s.recv(4096) if lire else b""


def lancer(dossier, sortie=subprocess.DEVNULL):
    env = {"SOMPITRA_DATA": dossier, "SOMPITRA_LISTEN": f"127.0.0.1:{PORT}", "SOMPITRA_ACCESS_KEY": CLE,
           "SOMPITRA_SECRET_KEY": SECRET, "SOMPITRA_MAX_OBJECT_MB": "5"}
    p = subprocess.Popen([BINAIRE], env=env, stdout=sortie)
    for _ in range(200):
        if subprocess.run([BINAIRE, "health"], env=env, stderr=subprocess.DEVNULL).returncode == 0:
            return p, env
        time.sleep(0.02)
    raise SystemExit("ÉCHEC : le service ne démarre pas")


def attendre(quoi, vrai, detail=""):
    if not vrai:
        raise SystemExit(f"ÉCHEC {quoi} {detail}")
    print(f"ok    {quoi}")


def hostile(dossier):
    p, env = lancer(dossier)
    attendre("dépôt", demander("PUT", "/tafarina/k", b"preuve")[0] == 200)
    vieux = datetime.datetime.now(datetime.timezone.utc) - datetime.timedelta(minutes=16)
    attendre("requête rejouée 16 minutes plus tard refusée", demander("GET", "/tafarina/k", instant=vieux)[0] == 403)
    attendre("sans signature", brut(b"GET /tafarina/k HTTP/1.1\r\nHost: x\r\n\r\n").startswith(b"HTTP/1.1 403"))
    s, _ = demander("PUT", "/tafarina/k", b"faux", empreinte=hashlib.sha256(b"autre").hexdigest())
    attendre("corps différent de son empreinte refusé", s == 400, s)
    attendre("ancien objet intact", demander("GET", "/tafarina/k") == (200, b"preuve"))
    for nom, valeur in (("If-None-Match", "*"), ("x-amz-copy-source", "/a/b"), ("x-amz-meta-a", "b")):
        s, _ = demander("PUT", "/tafarina/k", b"x", {nom: valeur})
        attendre(f"en-tête {nom} refusé", s in (400, 501), s)
    for chemin in ("/tafarina/../../etc/passwd", "/tafarina/%2e%2e%2f%2e%2e%2fetc/passwd", "/tafarina/%00", "/", "//", "/tafarina/%ff"):
        s = brut(f"GET {chemin} HTTP/1.1\r\nHost: x\r\n\r\n".encode()).split(b" ")[1]
        attendre(f"chemin {chemin}", s in (b"400", b"403"), s)
    entetes = "".join(f"{k}: {v}\r\n" for k, v in signer("PUT", "/tafarina/coupe", b"x" * 1000).items())
    brut(f"PUT /tafarina/coupe HTTP/1.1\r\n{entetes}Content-Length: 1000\r\n\r\nxxx".encode(), lire=False)
    time.sleep(0.2)
    attendre("dépôt coupé : rien n'est rangé", demander("GET", "/tafarina/coupe")[0] == 404)
    attendre("dépôt coupé : aucun reste", not os.listdir(f"{dossier}/tmp"))
    for n in range(300):
        try:
            brut(random.Random(n).randbytes(200) + b"\r\n\r\n", lire=False)
        except OSError:
            pass
    attendre("300 connexions d'octets au hasard", demander("GET", "/tafarina/k") == (200, b"preuve"))
    objet = next(f for f in pathlib.Path(dossier, "objects").rglob("*") if f.is_file())
    sain = objet.read_bytes()
    objet.write_bytes(b"P" + sain[1:])
    attendre("objet abîmé sur le disque : 500, pas un faux contenu", demander("GET", "/tafarina/k")[0] == 500)
    attendre("verify le signale", subprocess.run([BINAIRE, "verify"], env=env, capture_output=True).returncode == 1)
    objet.write_bytes(sain)
    os.chmod(f"{dossier}/tmp", 0o500)
    if os.getuid() != 0:
        attendre("disque en lecture seule : dépôt refusé", demander("PUT", "/tafarina/z", b"z")[0] == 500)
        time.sleep(1.1)  # le contrôle de santé vaut une seconde
        attendre("et service déclaré indisponible", subprocess.run([BINAIRE, "health"], env=env, capture_output=True).returncode == 1)
    os.chmod(f"{dossier}/tmp", 0o700)
    with tempfile.TemporaryDirectory() as sortie:
        attendre("export", subprocess.run([BINAIRE, "export", sortie], env=env, stdout=subprocess.DEVNULL).returncode == 0)
        attendre("fichier exporté sous sa clé", pathlib.Path(sortie, "k").read_bytes() == b"preuve")
    p.send_signal(signal.SIGTERM)
    attendre("arrêt propre", p.wait(10) == 0)


def journal_ferme(dossier):
    """Un journal qui ne peut plus s'écrire (disque plein, lecteur parti) ne doit pas arrêter le service."""
    p, _ = lancer(dossier, sortie=subprocess.PIPE)
    p.stdout.close()
    attendre("journal fermé : dépôt et lecture", demander("PUT", "/tafarina/j", b"j")[0] == 200 and demander("GET", "/tafarina/j") == (200, b"j"))
    p.send_signal(signal.SIGTERM)
    attendre("journal fermé : arrêt propre", p.wait(10) == 0)


def journal_bloque(dossier):
    """Un journal que personne ne lit ne doit retenir ni les requêtes, ni l'arrêt."""
    lu, ecrit = os.pipe()
    p, _ = lancer(dossier, sortie=ecrit)
    for _ in range(3000):
        brut(b"GET /tafarina/k HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
    attendre("journal bloqué : dépôt", demander("PUT", "/tafarina/b", b"b")[0] == 200)
    p.send_signal(signal.SIGTERM)
    attendre("journal bloqué : arrêt propre", p.wait(12) == 0)
    os.close(lu)
    os.close(ecrit)


def client_qui_ne_lit_pas(dossier):
    """Sans clé, en ne lisant jamais les réponses : la connexion doit être coupée, non gardée sans fin."""
    p, _ = lancer(dossier)
    s = socket.socket()
    s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 2048)
    s.connect(("127.0.0.1", PORT))
    s.setblocking(False)
    coupee, fin = False, time.monotonic() + 45
    while not coupee and time.monotonic() < fin:
        try:
            s.send(b"GET /tafarina/k HTTP/1.1\r\nHost: x\r\n\r\n" * 400)
        except BlockingIOError:
            time.sleep(0.2)
        except OSError:
            coupee = True
    s.close()
    attendre("client qui ne lit pas : coupé", coupee)
    p.send_signal(signal.SIGTERM)
    p.wait(12)


def places(dossier):
    """Toutes les places prises par des connexions sans clé : un vrai client passe quand même."""
    p, _ = lancer(dossier)
    gros = os.urandom(5 << 20)
    attendre("places : dépôt", demander("PUT", "/tafarina/gros", gros)[0] == 200)
    # Un transfert signé, lu lentement pendant toute l'attaque.
    lent = socket.socket()
    lent.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
    lent.connect(("127.0.0.1", PORT))
    entetes = "".join(f"{k}: {v}\r\n" for k, v in signer("GET", "/tafarina/gros").items())
    lent.sendall(f"GET /tafarina/gros HTTP/1.1\r\n{entetes}Connection: close\r\n\r\n".encode())
    recu = lent.recv(4096)
    fini, ouvertes = threading.Event(), []

    def attaquer():
        while not fini.is_set():
            try:
                s = socket.create_connection(("127.0.0.1", PORT), timeout=5)
                s.sendall(random.choice([b"", b"GET / HTTP/1.1\r\nHo", b"GET / HTTP/1.1\r\nHost: x\r\n\r\n"]))
                ouvertes.append(s)
            except OSError:
                pass
            if len(ouvertes) > 700:
                ouvertes.pop(0).close()

    fils = [threading.Thread(target=attaquer) for _ in range(4)]
    for f in fils:
        f.start()
    while len(ouvertes) < 600:
        time.sleep(0.01)
    pire, bons = 0, 0
    for _ in range(50):
        t = time.monotonic()
        try:
            bons += demander("GET", "/tafarina/gros")[1] == gros
        except (OSError, http.client.HTTPException):
            pass
        pire = max(pire, time.monotonic() - t)
        if pire > 1:
            break
        recu += lent.recv(4096)
    fini.set()
    for f in fils:
        f.join()
    attendre("places prises : 50 vraies lectures servies, chacune en moins d'une seconde", bons == 50 and pire < 1, f"{bons}, {pire:.2f} s")
    while bloc := lent.recv(1 << 20):
        recu += bloc
    attendre("places prises : le transfert signé en cours n'est pas coupé", recu.endswith(gros))
    for s in [lent, *ouvertes]:
        s.close()
    p.send_signal(signal.SIGTERM)
    attendre("places prises : arrêt propre", p.wait(12) == 0)


def coupures(dossier, tours=25):
    """Tue le service en pleine écriture : tout dépôt confirmé doit être relu, aucun objet ne doit être abîmé."""
    confirmes, verrou, alea = {}, threading.Lock(), random.Random(1)

    def deposer(tour, fil):
        i = 0
        while True:
            cle, corps = f"/tafarina/{fil}/{i % 5}", os.urandom(random.Random(tour * i + fil).randrange(1, 400_000))
            with verrou:
                confirmes[cle] = [*confirmes.get(cle, [None])[-1:], corps]  # l'ancien, puis celui en cours
            try:
                if demander("PUT", cle, corps)[0] != 200:
                    return
            except (OSError, http.client.HTTPException):
                return
            with verrou:
                confirmes[cle] = [corps]
            i += 1

    depots = 0
    for tour in range(tours):
        p, env = lancer(dossier)
        fils = [threading.Thread(target=deposer, args=(tour, f)) for f in range(6)]
        for f in fils:
            f.start()
        time.sleep(alea.uniform(0.05, 0.5))
        p.kill()
        p.wait()
        for f in fils:
            f.join()
        p, env = lancer(dossier)
        for cle, possibles in confirmes.items():
            s, corps = demander("GET", cle)
            trouve = corps if s == 200 else None
            attendu = trouve in possibles
            if not attendu:
                raise SystemExit(f"ÉCHEC tour {tour} : {cle} perdu ou abîmé (statut {s})")
            confirmes[cle] = [trouve]
            depots += 1
        controle = subprocess.run([BINAIRE, "verify"], env=env, capture_output=True, text=True)
        if controle.returncode:
            raise SystemExit(f"ÉCHEC tour {tour} : {controle.stderr}")
        p.kill()
        p.wait()
    print(f"ok    {tours} arrêts brutaux en pleine écriture, {depots} relectures, rien de perdu ni d'abîmé")


with tempfile.TemporaryDirectory() as d:
    hostile(d)
for essai in (places, journal_ferme, journal_bloque, client_qui_ne_lit_pas):
    with tempfile.TemporaryDirectory() as d:
        essai(d)
with tempfile.TemporaryDirectory() as d:
    coupures(d)

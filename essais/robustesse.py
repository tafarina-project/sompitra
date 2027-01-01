"""Requêtes hostiles et arrêts brutaux, contre le programme lui-même. Bibliothèque standard seulement.

    python3 essais/robustesse.py target/release/sompitra [petit disque]

Le petit disque est un dossier vide, seul sur un disque de 20 à 100 Mo, que l'essai remplit. Sans lui, l'essai du
disque plein n'est pas joué. Par exemple : sudo mount -t tmpfs -o size=30m,mode=1777 tmpfs /mnt/petit
"""
import atexit
import base64
import concurrent.futures
import datetime
import hashlib
import http.client
import multiprocessing
import os
import pathlib
import random
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time

from client import CLE, PORT, SECRET, demander, signer

BINAIRE = str(pathlib.Path(sys.argv[1]).resolve())
PETIT_DISQUE = sys.argv[2] if len(sys.argv) > 2 else None


def brut(texte, lire=True):
    with socket.create_connection(("127.0.0.1", PORT), timeout=5) as s:
        s.sendall(texte)
        return s.recv(4096) if lire else b""


def lancer(dossier, sortie=subprocess.DEVNULL, erreurs=None, **reglages):
    env = {"SOMPITRA_DATA": dossier, "SOMPITRA_LISTEN": f"127.0.0.1:{PORT}", "SOMPITRA_ACCESS_KEY": CLE,
           "SOMPITRA_SECRET_KEY": SECRET, "SOMPITRA_MAX_OBJECT_MB": "5", **reglages}
    p = subprocess.Popen([BINAIRE], env=env, stdout=sortie, stderr=erreurs)
    atexit.register(p.kill)  # un essai qui échoue ne laisse pas le service tourner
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
    for nom, calcul in (("Content-MD5", hashlib.md5), ("x-amz-checksum-sha256", hashlib.sha256)):
        juste = {nom: base64.b64encode(calcul(b"preuve").digest()).decode()}
        attendre(f"dépôt : {nom} juste accepté", demander("PUT", "/tafarina/k", b"preuve", juste)[0] == 200)
        s, r = demander("PUT", "/tafarina/k", b"abime", juste)
        attendre(f"dépôt : {nom} faux refusé", s == 400 and b"BadDigest" in r, s)
    s, _ = demander("PUT", "/tafarina/k", b"abime", {"Content-Type": "a" * 257})
    attendre("dépôt : Content-Type trop long refusé", s == 400, s)
    s, r = demander("PUT", "/tafarina/k", b"abime", {"Content-MD5": "illisible"})
    attendre("dépôt : Content-MD5 illisible refusé", s == 400 and b"InvalidDigest" in r, s)
    bon, faux = (base64.b64encode(hashlib.md5(c).digest()).decode() for c in (b"preuve", b"autre"))
    for nom, valeurs in (("Content-MD5", (bon, faux)), ("Content-Type", ("a/b", "c/d"))):
        entetes = "".join(f"{k}: {v}\r\n" for k, v in [*signer("PUT", "/tafarina/k", b"preuve").items(), *((nom, v) for v in valeurs)])
        r = brut(f"PUT /tafarina/k HTTP/1.1\r\n{entetes}Connection: close\r\nContent-Length: 6\r\n\r\npreuve".encode())
        attendre(f"dépôt : {nom} répété refusé", r.startswith(b"HTTP/1.1 400"), r[:30])
    statuts = [demander(m, "/tafarina/a%00b", b"x")[0] for m in ("PUT", "GET", "DELETE")]
    attendre("octet nul dans une clé : dépôt refusé, lecture et suppression permises", statuts == [400, 404, 204], statuts)
    lien = brut(b"GET /tafarina/k?X-Amz-Signature=00 HTTP/1.1\r\nHost: x\r\n\r\n")
    attendre("lien signé : dit non pris en charge", lien.startswith(b"HTTP/1.1 501"), lien[:30])
    sans = {"empreinte": "UNSIGNED-PAYLOAD"}
    demander("PUT", "/tafarina/sans", b"vrai")
    s, _ = demander("PUT", "/tafarina/sans", b"faux", **sans)
    attendre("dépôt sans empreinte refusé", s == 501, s)
    lu = demander("GET", "/tafarina/sans", **sans)
    attendre("lecture sans empreinte, et le dépôt refusé n'a rien changé", lu == (200, b"vrai"), lu)
    faux = signer("GET", "/tafarina/sans", **sans)
    faux["Authorization"] = faux["Authorization"][:-1] + ("0" if faux["Authorization"][-1] != "0" else "1")
    s, _ = demander("GET", "/tafarina/sans", entetes=faux, **sans)
    attendre("lecture sans empreinte et mal signée refusée", s == 403, s)
    statuts = [demander(m, "/tafarina/sans", **sans)[0] for m in ("HEAD", "DELETE", "HEAD")]
    attendre("en-têtes et suppression sans empreinte", statuts == [200, 204, 404], statuts)
    for nom, valeur in (("If-None-Match", "*"), ("x-amz-copy-source", "/a/b"), ("x-amz-meta-a", "b"), ("Content-Encoding", "gzip"),
                        ("Content-Disposition", "attachment"), ("Content-Language", "fr"), ("Cache-Control", "no-store"), ("Expires", "0"),
                        ("x-amz-write-offset-bytes", "6"), ("x-amz-inconnu", "x")):
        s, _ = demander("PUT", "/tafarina/k", b"x", {nom: valeur})
        attendre(f"dépôt : en-tête {nom} refusé", s == 501, s)
    s, _ = demander("PUT", "/tafarina/k", b"preuve", {"x-amz-storage-class": "STANDARD"})
    attendre("dépôt : en-tête sans effet accepté", s == 200, s)
    for methode in ("GET", "HEAD", "PUT", "DELETE"):
        s, _ = demander(methode, "/tafarina/k", b"x", {"If-Match": '"faux"'})
        attendre(f"{methode} : condition If-Match refusée", s == 501, s)
    for methode in ("GET", "HEAD"):
        s, _ = demander(methode, "/tafarina/k", entetes={"Range": "bytes=0-1"})
        attendre(f"{methode} : lecture partielle refusée", s == 501, s)
    lu = demander("GET", "/tafarina/k", entetes={"If-None-Match": '"faux"'})
    attendre("lecture : If-None-Match ignoré, objet intact", lu == (200, b"preuve"), lu)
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
    attendre("objet abîmé : HEAD le dit aussi", demander("HEAD", "/tafarina/k")[0] == 500)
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
        attendre("fichier exporté réservé à son compte", pathlib.Path(sortie, "k").stat().st_mode & 0o777 == 0o600)
    p.send_signal(signal.SIGTERM)
    attendre("arrêt propre", p.wait(10) == 0)


def rapport(dossier):
    """Le rapport est fermé par défaut, à part du service, et voit un objet abîmé sans qu'on le demande."""
    def lire(port, chemin="/metrics"):
        c = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
        c.request("GET", chemin)
        r = c.getresponse()
        return r.status, r.read().decode()

    p, _ = lancer(dossier)
    demander("PUT", "/tafarina/a", b"intact")
    demander("PUT", "/tafarina/b", b"bientot abime")
    attendre("rapport : absent du port des objets", lire(PORT)[0] == 403)
    p.terminate()
    p.wait(10)
    victime = max(pathlib.Path(dossier, "objects").glob("*/*"), key=lambda f: f.stat().st_size)
    victime.write_bytes(b"X" + victime.read_bytes()[1:])
    p, _ = lancer(dossier, SOMPITRA_REPORT_LISTEN=f"127.0.0.1:{PORT + 1}", SOMPITRA_CHECK_HOURS="1", erreurs=subprocess.DEVNULL)
    demander("GET", "/tafarina/a")
    muettes = [socket.create_connection(("127.0.0.1", PORT + 1)) for _ in range(20)]
    attendre("rapport assailli : le service répond", demander("GET", "/tafarina/a")[0] == 200)
    for m in muettes:
        m.close()
    time.sleep(0.5)
    statut, texte = lire(PORT + 1)
    attendre("rapport : servi", statut == 200, statut)
    for ligne in ("sompitra_objects 1", "sompitra_objects_damaged 1", 'sompitra_requests_total{method="GET",status="200"} 2'):
        attendre(f"rapport : {ligne}", ligne in texte.splitlines(), texte)
    attendre("rapport : ni clé d'accès, ni clé d'objet", SECRET not in texte and "tafarina" not in texte)
    attendre("rapport : rien d'autre à cette adresse", lire(PORT + 1, "/tafarina/a")[0] == 404)
    p.terminate()
    attendre("rapport : arrêt propre", p.wait(10) == 0)


def journal_ferme(dossier):
    """Un journal qui ne peut plus s'écrire (disque plein, lecteur parti) ne doit pas arrêter le service."""
    p, _ = lancer(dossier, sortie=subprocess.PIPE)
    p.stdout.close()
    attendre("journal fermé : dépôt et lecture", demander("PUT", "/tafarina/j", b"j")[0] == 200 and demander("GET", "/tafarina/j") == (200, b"j"))
    p.send_signal(signal.SIGTERM)
    attendre("journal fermé : arrêt propre", p.wait(10) == 0)


def journal_lisible(dossier):
    """Un inconnu ne peut pas écrire dans le journal de quoi commander le terminal de qui le lit."""
    chemin = pathlib.Path(dossier, "journal")
    with open(chemin, "wb") as sortie:
        p, _ = lancer(dossier, sortie=sortie)
        for octets in (b"\xc2\x9b31m", b"\xe2\x80\xae", b"\xc2\x85x", b"\x1b[31m"):
            brut(b"GET /" + octets + b"marque HTTP/1.1\r\nHost: x\r\n\r\n")
        p.terminate()
        p.wait(10)
    texte = chemin.read_bytes()
    attendre("journal : chemins d'inconnus échappés", rb"\xc2\x9b31mmarque" in texte and texte.count(b"marque") >= 2)
    lignes = [l for l in texte.splitlines() if b"marque" in l]
    attendre("journal : aucun caractère de commande", all(32 <= o < 127 for l in lignes for o in l))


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


def attendre_une_place():
    debut = time.monotonic()
    c = http.client.HTTPConnection("127.0.0.1", PORT, timeout=70)
    c.request("GET", "/tafarina/grand", headers=signer("GET", "/tafarina/grand"))
    statut = c.getresponse().status
    c.close()
    return statut, time.monotonic() - debut


def clients_lents(dossier):
    """192 clients lisent à 20 Ko par seconde : aucun n'est pris pour un muet, et ils ne retiennent personne."""
    p, _ = lancer(dossier, SOMPITRA_MAX_OBJECT_MB="50")
    demander("PUT", "/tafarina/grand", bytes(40 << 20))
    demander("PUT", "/tafarina/petit", b"x")
    lents = []
    for _ in range(192):
        l = socket.socket()
        l.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 65536)
        l.connect(("127.0.0.1", PORT))
        entetes = "".join(f"{n}: {v}\r\n" for n, v in signer("GET", "/tafarina/grand").items())
        l.sendall(f"GET /tafarina/grand HTTP/1.1\r\n{entetes}\r\n".encode())
        l.settimeout(30)
        lents.append(l)
    # Un premier octet reçu prouve la place prise. Alors 64 grandes lectures de plus attendent, sans arrêter les petites.
    for l in lents:
        l.recv(1)
        l.settimeout(5)
    grandes = concurrent.futures.ThreadPoolExecutor(64)
    attentes = [grandes.submit(attendre_une_place) for _ in range(64)]
    debut, coupes, pire = time.monotonic(), 0, 0
    while time.monotonic() < debut + 42:
        for l in lents:
            try:
                coupes += not l.recv(20_000)
            except OSError:
                coupes += 1
        avant = time.monotonic()
        servies = demander("GET", "/tafarina/petit")[0], demander("HEAD", "/tafarina/petit")[0]
        pire = max(pire, time.monotonic() - avant if servies == (200, 200) else 999)
        time.sleep(1)
        if coupes:
            break
    attendre("192 clients lents pendant 42 s : aucun coupé", not coupes, coupes)
    attendre("192 clients lents : petite lecture et en-têtes servis en moins d'une seconde", pire < 1, pire)
    issues = [a.result() for a in attentes]
    attendre("192 clients lents : une grande lecture de plus reçoit SlowDown en 30 s",
             all(s == 503 and 29 < t < 33 for s, t in issues), issues)
    for l in lents:
        l.close()
    p.terminate()
    attendre("192 clients lents : arrêt propre", p.wait(10) == 0)


def lecteurs_immobiles(dossier):
    """511 lectures signées que personne ne lit : le service reste joignable, puis se remet."""
    p, _ = lancer(dossier, SOMPITRA_MAX_OBJECT_MB="50")
    demander("PUT", "/tafarina/grand", bytes(40 << 20))
    demander("PUT", "/tafarina/petit", b"x")
    entetes = "".join(f"{n}: {v}\r\n" for n, v in signer("GET", "/tafarina/grand").items())
    muets = []
    for _ in range(511):
        muets.append(socket.create_connection(("127.0.0.1", PORT)))
        muets[-1].sendall(f"GET /tafarina/grand HTTP/1.1\r\n{entetes}\r\n".encode())
    time.sleep(3)
    debut = time.monotonic()
    servis = [demander(*d)[0] for d in (("HEAD", "/tafarina/grand"), ("GET", "/tafarina/petit"), ("DELETE", "/tafarina/petit"))]
    duree = time.monotonic() - debut
    attendre("511 lecteurs immobiles : en-têtes, petite lecture et suppression servis en moins d'une seconde",
             servis == [200, 200, 204] and duree < 1, (servis, duree))
    memoire = int(re.search(r"VmHWM:\s+(\d+)", pathlib.Path(f"/proc/{p.pid}/status").read_text())[1]) // 1024
    attendre("511 lecteurs immobiles : moins de 300 Mo", memoire < 300, memoire)
    for m in muets:
        m.close()
    time.sleep(1)
    attendre("511 lecteurs immobiles partis : lecture servie", demander("GET", "/tafarina/grand")[0] == 200)
    p.terminate()
    attendre("511 lecteurs immobiles : arrêt propre", p.wait(12) == 0)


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


MORCEAUX = [b"\0", b"%", b"%2", b"%00", b"\r\n", b";", b",", b"=", b"/", b"\xff", b"9" * 25, b"-1", b"T", b"Z", "é".encode(),
            b" " * 50, b"a" * 3000, b"Transfer-Encoding: chunked\r\n", b"Content-Length: 5\r\n", b"Expect: 100-continue\r\n"]


def deformer(graine, combien=10_000):
    """Envoie de vraies requêtes signées, abîmées au hasard. Rend le nombre de celles qui sont parties."""
    alea, parties = random.Random(graine), 0
    modeles = [b"GET /health HTTP/1.1\r\nHost: x\r\n\r\n"]
    for methode in ("PUT", "GET", "HEAD", "DELETE"):
        corps = b"abc" * 30 if methode == "PUT" else b""
        entetes = "".join(f"{k}: {v}\r\n" for k, v in signer(methode, "/tafarina/f", corps).items())
        modeles.append(f"{methode} /tafarina/f HTTP/1.1\r\n{entetes}Content-Length: {len(corps)}\r\n\r\n".encode() + corps)
    for _ in range(combien):
        texte = bytearray(alea.choice(modeles))
        for _ in range(alea.randrange(1, 5)):
            if not texte:
                break
            i = alea.randrange(len(texte))
            geste = alea.randrange(4)
            if geste == 0:
                texte[i] = alea.randrange(256)
            elif geste == 1:
                texte[i:i] = alea.choice(MORCEAUX)
            elif geste == 2:
                del texte[i:i + alea.randrange(1, 30)]
            else:
                j = alea.randrange(len(texte))
                texte[i:i] = texte[j:j + alea.randrange(80)]
        try:
            with socket.create_connection(("127.0.0.1", PORT), timeout=5) as s:
                s.sendall(bytes(texte) * alea.choice([1, 1, 3]))
                parties += 1
                s.settimeout(0.02)
                s.recv(4096)
        except OSError:
            pass
    return parties


def deformees(dossier):
    """Aucune requête déformée ne doit faire paniquer le service, ni toucher un autre objet que celui qui est signé."""
    with tempfile.TemporaryFile() as erreurs:
        p, env = lancer(dossier, erreurs=erreurs)
        demander("PUT", "/tafarina/temoin", b"temoin")
        with multiprocessing.get_context("fork").Pool(8) as fils:
            parties = sum(fils.map(deformer, range(8)))
        attendre("requêtes déformées envoyées", parties > 70_000, parties)
        attendre("requêtes déformées : le service répond", demander("GET", "/tafarina/temoin") == (200, b"temoin"))
        attendre("requêtes déformées : l'objet signé est absent ou exact",
                 demander("GET", "/tafarina/f")[1] == b"abc" * 30 or demander("GET", "/tafarina/f")[0] == 404)
        objets = sum(f.is_file() for f in pathlib.Path(dossier, "objects").rglob("*"))
        attendre("requêtes déformées : aucun autre objet", objets <= 2, objets)
        attendre("requêtes déformées : verify", subprocess.run([BINAIRE, "verify"], env=env, capture_output=True).returncode == 0)
        p.send_signal(signal.SIGTERM)
        attendre("requêtes déformées : arrêt propre", p.wait(12) == 0)
        attendre("requêtes déformées : aucun reste", not os.listdir(f"{dossier}/tmp"))
        erreurs.seek(0)
        texte = erreurs.read()
        attendre("requêtes déformées : aucune panique", b"panicked" not in texte, texte[:500])


def se_disputer(graine, combien=600):
    """Dépose, lit et supprime trois clés au hasard. Chaque contenu porte l'empreinte de sa clé et de lui-même."""
    alea, bilan = random.Random(graine), {}
    for _ in range(combien):
        cle, geste = f"/tafarina/c{alea.randrange(3)}", alea.random()
        try:
            if geste < 0.35:
                suite = os.urandom(alea.choice([10, 60_000, 65_000, 300_000, 2_000_000]))
                vu = "PUT", demander("PUT", cle, hashlib.sha256(cle.encode() + suite).digest() + suite)[0]
            elif geste < 0.45:
                vu = "DELETE", demander("DELETE", cle)[0]
            else:
                statut, corps = demander("GET", cle)
                juste = statut != 200 or corps[:32] == hashlib.sha256(cle.encode() + corps[32:]).digest()
                vu = "GET", statut if juste else "contenu faux"
        except (OSError, http.client.HTTPException) as e:
            vu = "coupure", type(e).__name__
        bilan[vu] = bilan.get(vu, 0) + 1
    return bilan


def concurrence(dossier):
    """Douze clients sur trois clés : jamais un contenu mêlé, coupé ou d'une autre clé, ni une erreur."""
    p, env = lancer(dossier)
    with multiprocessing.get_context("fork").Pool(12) as fils:
        travail, controles = fils.map_async(se_disputer, range(12), chunksize=1), []
        while not travail.ready():
            controles.append(subprocess.run([BINAIRE, "verify"], env=env, capture_output=True).returncode)
            travail.wait(0.5)
        bilan = {}
        for un in travail.get():
            for vu, n in un.items():
                bilan[vu] = bilan.get(vu, 0) + n
    permis = {("PUT", 200), ("DELETE", 204), ("GET", 200), ("GET", 404)}
    attendre(f"{sum(bilan.values())} opérations concurrentes, toutes justes", set(bilan) == permis, bilan)
    attendre("concurrence : verify pendant et après", not any(controles)
             and subprocess.run([BINAIRE, "verify"], env=env, capture_output=True).returncode == 0, controles)
    p.send_signal(signal.SIGTERM)
    attendre("concurrence : arrêt propre", p.wait(12) == 0)
    attendre("concurrence : aucun reste", not os.listdir(f"{dossier}/tmp"))


def disque_plein(petit):
    """Disque plein : les dépôts sont refusés sans rien abîmer ni laisser, et tout repart dès qu'il y a de la place."""
    taille = shutil.disk_usage(petit).total
    if not os.path.ismount(petit) or not 20 << 20 <= taille <= 100 << 20 or os.listdir(petit):
        raise SystemExit(f"ÉCHEC : {petit} n'est pas un disque à part, vide, de 20 à 100 Mo")
    with tempfile.TemporaryDirectory(dir=petit) as dossier, tempfile.TemporaryFile() as erreurs:
        p, env = lancer(dossier, erreurs=erreurs)

        def sante():
            time.sleep(1.1)  # le contrôle de santé vaut une seconde
            return subprocess.run([BINAIRE, "health"], env=env, capture_output=True).returncode

        def deposer(cle, corps):
            # Refusé en plein envoi, le client voit la réponse 500 ou la connexion fermée, selon l'instant.
            try:
                return demander("PUT", cle, corps)[0]
            except (BrokenPipeError, ConnectionResetError):
                return 500

        def restes():
            fin = time.monotonic() + 2
            while os.listdir(f"{dossier}/tmp") and time.monotonic() < fin:
                time.sleep(0.05)
            return os.listdir(f"{dossier}/tmp")

        gros, ranges = os.urandom(4 << 20), 0
        while (statut := deposer(f"/tafarina/{ranges}", gros)) == 200:
            ranges += 1
        attendre(f"disque plein après {ranges} dépôts : le suivant est refusé", statut == 500 and ranges > 2, statut)
        attendre("disque plein : le dépôt refusé n'existe pas", demander("GET", f"/tafarina/{ranges}")[0] == 404)
        attendre("disque plein : remplacement refusé", deposer("/tafarina/0", gros[::-1]) == 500)
        attendre("disque plein : l'ancien contenu reste", demander("GET", "/tafarina/0") == (200, gros))
        attendre("disque plein : aucun reste", not restes())
        # Plein à l'octet près : le témoin du contrôle de santé ne s'écrit plus non plus.
        bouchon = pathlib.Path(petit, "bouchon")
        with bouchon.open("wb", buffering=0) as f:
            try:
                while f.write(bytes(4096)):
                    pass
            except OSError:
                pass
        attendre("plus un octet : service déclaré indisponible", sante() == 1 and sante() == 1)
        attendre("plus un octet : lecture servie", demander("GET", "/tafarina/0") == (200, gros))
        copie = pathlib.Path(petit, "copie")
        s = subprocess.run([BINAIRE, "export", str(copie)], env=env, capture_output=True).returncode
        attendre("plus un octet : export en échec, sans fichier tronqué", s == 1 and not list(copie.glob("*")), s)
        shutil.rmtree(copie, ignore_errors=True)
        attendre("plus un octet : aucun reste", not restes(), restes())
        attendre("plus un octet : suppression", demander("DELETE", "/tafarina/1")[0] == 204)
        bouchon.unlink()
        attendre("place rendue : dépôt et santé", demander("PUT", "/tafarina/1", gros)[0] == 200 and sante() == 0)
        attendre("place rendue : verify", subprocess.run([BINAIRE, "verify"], env=env, capture_output=True).returncode == 0)
        p.send_signal(signal.SIGTERM)
        attendre("disque plein : arrêt propre", p.wait(12) == 0)
        erreurs.seek(0)
        attendre("disque plein : aucune panique", b"panicked" not in erreurs.read())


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


def garde(dossier):
    """Un objet gardé résiste aux suppressions et aux remplacements, même simultanés, même sans le réglage."""
    p, env = lancer(dossier)
    demander("PUT", "/tafarina/avant", b"libre")
    p.terminate()
    p.wait()
    p, env = lancer(dossier, SOMPITRA_KEEP_DAYS="30")
    preuve = os.urandom(200_000)
    attendre("garde : dépôt accepté", demander("PUT", "/tafarina/preuve", preuve)[0] == 200)
    s, corps = demander("DELETE", "/tafarina/preuve")
    attendre("garde : suppression refusée", s == 403 and b"AccessDenied" in corps, (s, corps))
    attendre("garde : remplacement refusé", demander("PUT", "/tafarina/preuve", b"autre")[0] == 403)
    attendre("garde : même dépôt renvoyé, accepté", demander("PUT", "/tafarina/preuve", preuve)[0] == 200)
    attendre("garde : un objet déposé avant reste libre", demander("DELETE", "/tafarina/avant")[0] == 204)

    premiers = {}

    def disputer(fil):
        """Chacun dépose et supprime les mêmes clés : le premier contenu accepté doit rester."""
        alea, gagnes = random.Random(fil), []
        for _ in range(150):
            cle = f"/tafarina/dispute/{alea.randrange(20)}"
            if alea.random() < 0.6:
                corps = f"{fil}-{alea.random()}".encode()
                if demander("PUT", cle, corps)[0] == 200:
                    gagnes.append((cle, corps))
            elif demander("DELETE", cle)[0] == 204:
                gagnes.append((cle, None))  # permis seulement tant que la clé n'existe pas
        return gagnes

    with concurrent.futures.ThreadPoolExecutor(8) as pool:
        for cle, corps in (g for gagnes in pool.map(disputer, range(8)) for g in gagnes):
            if corps is not None:
                premiers.setdefault(cle, []).append(corps)
    attendre("garde : un seul dépôt accepté par clé, huit clients à la fois",
             premiers and all(len(c) == 1 and demander("GET", cle) == (200, c[0]) for cle, c in premiers.items()), premiers)
    p.kill()
    p.wait()
    p, env = lancer(dossier)
    attendre("garde : le réglage retiré, l'objet reste gardé",
             demander("DELETE", "/tafarina/preuve")[0] == 403 and demander("GET", "/tafarina/preuve") == (200, preuve))
    attendre("garde : les nouveaux dépôts sont libres",
             demander("PUT", "/tafarina/n", b"1")[0] == 200 and demander("DELETE", "/tafarina/n")[0] == 204)
    attendre("garde : verify", subprocess.run([BINAIRE, "verify"], env=env, capture_output=True).returncode == 0)
    p.kill()
    p.wait()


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
for essai in (deformees, concurrence, garde, places, rapport, journal_ferme, journal_lisible, journal_bloque, client_qui_ne_lit_pas, clients_lents, lecteurs_immobiles):
    with tempfile.TemporaryDirectory() as d:
        essai(d)
with tempfile.TemporaryDirectory() as d:
    coupures(d)
if PETIT_DISQUE:
    disque_plein(PETIT_DISQUE)
else:
    print("--    disque plein : non joué, aucun petit disque donné")

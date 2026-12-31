"""Coupures de courant : une machine virtuelle éteinte net en pleine écriture, sur un disque qui perd son cache.

    docker build -t sompitra-coupure -f essais/coupure/Dockerfile essais
    docker run --rm -v "$PWD/target/release/sompitra:/sompitra:ro" sompitra-coupure ext4 5

Arguments : système de fichiers (ext4 ou xfs), nombre de coupures, graine du hasard (1 par défaut).

Tout dépôt et toute suppression confirmés doivent être retrouvés, et aucun objet ne doit être abîmé.
"""
import gzip
import hashlib
import http.client
import os
import pathlib
import random
import shutil
import subprocess
import sys
import threading
import time

from client import PORT, demander
from disque import Disque, formater

SYSTEME, COUPURES = sys.argv[1], int(sys.argv[2])
GRAINE = int(sys.argv[3]) if len(sys.argv) > 3 else 1
ICI = pathlib.Path(__file__).parent
TRAVAIL = pathlib.Path("/tmp/coupure")
CONSOLE = TRAVAIL / "console"


def amorce():
    """Le disque de démarrage : busybox, les pilotes nécessaires et le service."""
    racine = TRAVAIL / "racine"
    for d in ("bin", "proc", "sys", "dev", "data", "modules"):
        (racine / d).mkdir(parents=True)
    shutil.copy("/bin/busybox.static", racine / "bin/busybox")
    (racine / "bin/sh").symlink_to("busybox")
    shutil.copy("/sompitra", racine / "sompitra")
    shutil.copy(ICI / "demarrer.sh", racine / "init")
    for f in ("init", "sompitra"):
        (racine / f).chmod(0o755)
    (racine / "systeme").write_text(SYSTEME + "\n")
    version, ordre = next(pathlib.Path("/lib/modules").iterdir()).name, []
    for module in ("virtio_blk", "virtio_net", SYSTEME):
        for ligne in subprocess.check_output(["modprobe", "-S", version, "--show-depends", module], text=True).splitlines():
            if ligne.startswith("insmod") and (chemin := pathlib.Path(ligne.split()[1])).stem not in ordre:
                (racine / "modules" / chemin.stem).write_bytes(gzip.decompress(chemin.read_bytes()))
                ordre.append(chemin.stem)
    (racine / "modules/ordre").write_text("".join(f"/modules/{m}\n" for m in ordre))
    subprocess.run("find . | cpio -o -H newc --quiet > ../amorce", shell=True, cwd=racine, check=True)


def lancer(disque):
    disque.servir()
    CONSOLE.unlink(missing_ok=True)
    acceleration = ["-accel", "kvm", "-cpu", "host"] if os.access("/dev/kvm", os.W_OK) else ["-accel", "tcg", "-cpu", "max"]
    return subprocess.Popen([
        "qemu-system-x86_64", *acceleration, "-m", "512", "-smp", "2", "-display", "none", "-no-reboot", "-nodefaults",
        "-kernel", "/boot/vmlinuz-virt", "-initrd", TRAVAIL / "amorce", "-append", "console=ttyS0 quiet panic=-1",
        "-serial", f"file:{CONSOLE}",
        "-drive", f"file=nbd+unix:///?socket={TRAVAIL}/disque,format=raw,if=virtio,cache=writeback",
        "-nic", f"user,model=virtio-net-pci,hostfwd=tcp:127.0.0.1:{PORT}-10.0.2.15:3900",
    ])


def console():
    return CONSOLE.read_text(errors="replace") if CONSOLE.exists() else ""


def allumer(disque):
    """Démarre la machine. Le service doit répondre à l'intérieur ; le réseau de QEMU, lui, a droit à un autre essai."""
    for _ in range(3):
        machine = lancer(disque)
        fin = time.monotonic() + 90
        while "SERVICE PRET" not in console():
            if time.monotonic() > fin or machine.poll() is not None:
                etat = machine.poll()
                machine.kill()
                etapes = "\n".join(l for l in console().splitlines() if l.startswith("ETAPE")) or "aucune étape : premier programme jamais lancé"
                raise SystemExit(f"ÉCHEC : le service ne démarre pas dans la machine (QEMU : {etat})\n{etapes}\n--- console\n{console()[-4000:]}")
            time.sleep(0.05)
        fin, dernier = time.monotonic() + 15, None
        while time.monotonic() < fin:
            try:
                dernier = demander("GET", "/tafarina/absent")[0]
                if dernier == 404:
                    return machine
                raise SystemExit(f"ÉCHEC : le service démarré répond {dernier}")
            except (OSError, http.client.HTTPException) as e:
                dernier = repr(e)
                time.sleep(0.05)
        print(f"      réseau de QEMU muet alors que le service répond dans la machine ({dernier}) : machine relancée", flush=True)
        machine.kill()
        machine.wait()
        disque.fil.join()
    raise SystemExit("ÉCHEC : trois machines de suite sans réseau")


def ecrire(graine, fil, etats, fini):
    """Dépose et supprime sans arrêt. `etats` garde, pour chaque clé, ce que l'on a le droit de retrouver."""
    alea = random.Random(graine)
    while not fini.is_set():
        cle = f"/tafarina/{fil}/{alea.randrange(12)}"
        avant = etats.get(cle, [None])[-1]
        corps = None if avant and alea.random() < 0.3 else alea.randbytes(alea.choice([20, 3_000, 70_000, 300_000]))
        etats[cle] = [avant, corps]
        try:
            statut = demander("PUT", cle, corps)[0] if corps else demander("DELETE", cle)[0]
        except (OSError, http.client.HTTPException):
            return
        if statut != (200 if corps else 204):
            fini.set()
            etats["refus"] = statut
            return
        etats[cle] = [corps]
        etats["confirmes"] = etats.get("confirmes", 0) + 1


def nom(corps):
    return "absent" if corps is None else f"{len(corps)} octets, {hashlib.sha256(corps).hexdigest()[:8]}"


shutil.rmtree(TRAVAIL, ignore_errors=True)
TRAVAIL.mkdir()
amorce()
formater(SYSTEME, TRAVAIL / "image", 320 << 20)
disque, alea = Disque(TRAVAIL / "image", str(TRAVAIL / "disque")), random.Random(GRAINE)
etats, relus, attente, perdus, confirmes = [{} for _ in range(6)], 0, 0, 0, 0
machine = allumer(disque)
for tour in range(1, COUPURES + 1):
    fini = threading.Event()
    fils = [threading.Thread(target=ecrire, args=(GRAINE * 10_000 + tour * 100 + f, f, etats[f], fini)) for f in range(len(etats))]
    for f in fils:
        f.start()
    time.sleep(alea.uniform(1, 4))
    disque.eteindre()
    machine.kill()
    machine.wait()
    fini.set()
    for f in fils:
        f.join()
    a, p = disque.couper(alea, garde=0 if tour == 1 else alea.choice([0, 0.5, 0.9]))
    attente, perdus = attente + a, perdus + p
    machine = allumer(disque)
    if "VERIFY 0" not in console():
        raise SystemExit(f"ÉCHEC coupure {tour} : des objets sont abîmés\n{console()[-600:]}")
    for etat in etats:
        confirmes += etat.pop("confirmes", 0)
        if statut := etat.pop("refus", None):
            raise SystemExit(f"ÉCHEC avant la coupure {tour} : statut {statut}")
        for cle, permis in etat.items():
            statut, corps = demander("GET", cle)
            corps = corps if statut == 200 else None
            if statut not in (200, 404) or corps not in permis:
                raise SystemExit(f"ÉCHEC coupure {tour} : {cle} rend {statut}, {nom(corps)} ; attendu : {' ou '.join(map(nom, permis))}")
            etat[cle] = [corps]
            relus += 1
machine.kill()
machine.wait()
disque.fil.join()
print(f"ok    {SYSTEME} : {COUPURES} coupures de courant, {confirmes} écritures confirmées, {relus} relectures, rien de perdu ni d'abîmé")
print(f"      {disque.synchronisations} synchronisations ; {attente} blocs non synchronisés au moment des coupures, dont {perdus} perdus")
if not perdus or confirmes < 5 * COUPURES:
    raise SystemExit("ÉCHEC : trop peu d'écritures ou de pertes, l'essai ne prouve rien")

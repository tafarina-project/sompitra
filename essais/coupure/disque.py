"""Un disque réseau (NBD) qui se comporte, à la coupure, comme un disque dont le cache n'est pas protégé.

Ce que la machine a demandé de synchroniser reste. Du reste, chaque bloc de 4 Ko est gardé ou perdu au
hasard, dans n'importe quel ordre.
"""
import os
import socket
import struct
import threading
import time

BLOC = 4096
DUREE = 0.008   # d'une synchronisation, en secondes : celle d'un disque courant


class Disque:
    def __init__(self, image, adresse):
        self.vu = bytearray(open(image, "rb").read())   # ce que lit la machine
        self.sur = bytearray(self.vu)                   # ce qui résiste à une coupure
        self.attente, self.synchronisations = set(), 0
        self.eteint = threading.Event()
        self.ecoute = socket.socket(socket.AF_UNIX)
        self.ecoute.bind(adresse)
        self.ecoute.listen()

    def servir(self):
        """Sert une machine, jusqu'à ce qu'elle disparaisse."""
        self.eteint.clear()
        self.fil = threading.Thread(target=self._servir, daemon=True)
        self.fil.start()

    def eteindre(self):
        """Le courant s'arrête, de préférence au pire moment : quand des écritures attendent d'être synchronisées.
        Plus rien ne l'est ensuite, même une demande en cours."""
        fin = time.monotonic() + 2
        while not self.attente and time.monotonic() < fin:
            time.sleep(0.0005)
        self.eteint.set()

    def couper(self, alea, garde):
        """À appeler une fois la machine morte. Rend le nombre de blocs en attente et celui des blocs perdus."""
        self.fil.join()
        perdus = 0
        for b in sorted(self.attente):
            morceau = slice(b * BLOC, (b + 1) * BLOC)
            if alea.random() < garde:
                self.sur[morceau] = self.vu[morceau]
            else:
                self.vu[morceau] = self.sur[morceau]
                perdus += 1
        en_attente = len(self.attente)
        self.attente.clear()
        return en_attente, perdus

    def _servir(self):
        s, _ = self.ecoute.accept()
        try:
            self._negocier(s)
            self._requetes(s)
        except (ConnectionError, EOFError):
            pass
        finally:
            s.close()

    @staticmethod
    def _lire(s, n):
        recu = bytearray()
        while len(recu) < n:
            bloc = s.recv(n - len(recu))
            if not bloc:
                raise EOFError
            recu += bloc
        return bytes(recu)

    def _negocier(self, s):
        s.sendall(b"NBDMAGICIHAVEOPT" + struct.pack(">H", 3))
        self._lire(s, 4)
        while True:
            _, option, longueur = struct.unpack(">8sII", self._lire(s, 16))
            self._lire(s, longueur)

            def repondre(genre, corps=b""):
                s.sendall(struct.pack(">QIII", 0x3E889045565A9, option, genre, len(corps)) + corps)

            if option in (6, 7):                        # INFO, GO : la taille, et « je sais synchroniser »
                repondre(3, struct.pack(">HQH", 0, len(self.vu), 0b101))
                repondre(1)
                if option == 7:
                    return
            elif option == 2:                           # ABORT
                repondre(1)
                raise EOFError
            else:
                repondre(0x80000001)                    # option inconnue

    def _requetes(self, s):
        while True:
            _, _, genre, repere, debut, longueur = struct.unpack(">IHHQQI", self._lire(s, 28))
            rendu, erreur = b"", 0
            if genre == 0:
                rendu = self.vu[debut:debut + longueur]
            elif genre == 1:
                self.vu[debut:debut + longueur] = self._lire(s, longueur)
                self.attente.update(range(debut // BLOC, (debut + longueur - 1) // BLOC + 1))
            elif genre == 2:
                return
            elif genre == 3:
                if self.eteint.wait(DUREE):
                    return
                for b in self.attente:
                    self.sur[b * BLOC:(b + 1) * BLOC] = self.vu[b * BLOC:(b + 1) * BLOC]
                self.attente.clear()
                self.synchronisations += 1
            else:
                erreur = 22
            s.sendall(struct.pack(">IIQ", 0x67446698, erreur, repere) + rendu)


def formater(systeme, image, taille):
    with open(image, "wb") as f:
        f.truncate(taille)
    assert os.system(f"mkfs.{systeme} -q {image}") == 0

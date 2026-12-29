# Sompitra

> En malgache, *sompitra* est le silo où l'on garde la récolte.

Petit moteur de stockage objet compatible S3, écrit en Rust, pour les pièces jointes de
[Tafarina](https://github.com/tafarina-project/tafarina). Il garde des fichiers et les rend intacts ;
il ne fait rien d'autre.

> **Jeune** : première version, la 0.1.0. Les essais couvrent les arrêts brutaux du service, pas une vraie
> coupure de courant. Sauvegarder les objets, comme toute donnée que l'on ne peut pas recréer.

## Ce qu'il fait

- **Déposer, lire, supprimer** un objet, avec la signature AWS version 4 : un seau, une clé d'accès.
- **Ne confirmer que ce qui est sur le disque** : le fichier est synchronisé, puis renommé. Un dépôt coupé
  ne laisse rien, et l'objet qu'il remplaçait reste entier.
- **Ne jamais rendre un faux contenu** : l'empreinte SHA-256 est contrôlée au dépôt et avant chaque
  lecture. Un objet abîmé donne une erreur.
- **Tenir en peu de place** : une image de 1,3 Mo sans shell ni bibliothèque, un service sans privilège.

## Ce qu'il ne fait pas

Liste des objets, dépôt en plusieurs parties, liens signés, lecture partielle, métadonnées, versions,
plusieurs seaux ou clés, réplication, HTTPS. Une demande de ce genre reçoit une erreur `NotImplemented` ;
seul l'en-tête `Range` est ignoré, l'objet est rendu en entier. Le service parle HTTP : le garder sur un
réseau interne, ou derrière un proxy qui porte le HTTPS.

## Essayer

```bash
docker run -d --name sompitra --read-only --cap-drop ALL -v objets:/data \
  -e SOMPITRA_ACCESS_KEY=tafarina -e SOMPITRA_SECRET_KEY="$(openssl rand -hex 32)" \
  ghcr.io/tafarina-project/sompitra:v0.1.0
```

Dans Tafarina, Administration › Messagerie et stockage : adresse `http://sompitra:3900`, région
`us-east-1`, seau `tafarina`, adressage par chemin, et les deux clés.

| Réglage | Défaut | |
|---|---|---|
| `SOMPITRA_ACCESS_KEY` | obligatoire | Clé d'accès |
| `SOMPITRA_SECRET_KEY` | obligatoire | Clé secrète, 32 caractères au moins ; ou `SOMPITRA_SECRET_KEY_FILE`, un fichier qui la contient |
| `SOMPITRA_BUCKET` | `tafarina` | Nom du seau |
| `SOMPITRA_REGION` | `us-east-1` | Région attendue dans les signatures |
| `SOMPITRA_MAX_OBJECT_MB` | `100` | Taille maximale d'un objet |
| `SOMPITRA_DATA` | `/data` | Dossier des objets |
| `SOMPITRA_LISTEN` | `0.0.0.0:3900` | Adresse d'écoute |

| Commande | Effet |
|---|---|
| `sompitra` | Démarre le service |
| `sompitra verify` | Relit chaque objet et contrôle son empreinte |
| `sompitra export <dossier>` | Recopie chaque objet dans un fichier au nom de sa clé |
| `sompitra import <dossier>` | L'inverse de l'export, service arrêté : range chaque fichier sous la clé de son chemin |
| `sompitra health` | 0 si le service répond et peut écrire ; aussi `GET /health` |

**Sauvegarder** : copier le dossier des objets, même service en marche. Chaque fichier est complet ou
absent, et `sompitra verify` contrôle la copie.

## Reprendre les fichiers d'un autre stockage

Copier le seau dans un dossier, par exemple avec `rclone copy`, puis le ranger avant de démarrer le
service. Le dossier doit être lisible par l'utilisateur 10001.

```bash
docker run --rm -v objets:/data -v "$PWD/reprise":/reprise:ro \
  ghcr.io/tafarina-project/sompitra:v0.1.0 import /reprise
```

## Vérifier, construire et éprouver

```bash
gh attestation verify oci://ghcr.io/tafarina-project/sompitra:v0.1.0 --repo tafarina-project/sompitra
```

```bash
docker build -t sompitra .
cargo test
cargo build --release
python3 essais/robustesse.py target/release/sompitra
dotnet run --project essais/sdk-tafarina -- http://127.0.0.1:3900 <clé d'accès> <clé secrète>
```

Les choix et leurs raisons : [ADR-0001](docs/decisions/adr-0001-un-moteur-s3-reduit-au-besoin.md).

## Licence

[Apache 2.0](LICENSE).

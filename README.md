<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/marque/sompitra-embleme-inverse.svg" />
  <img src="docs/marque/sompitra-embleme.svg" alt="" width="96" height="96" />
</picture>

# Sompitra

**Petit moteur de stockage objet compatible S3, pour les applications qui gardent des fichiers**

[![CI](https://github.com/tafarina-project/sompitra/actions/workflows/ci.yml/badge.svg)](https://github.com/tafarina-project/sompitra/actions/workflows/ci.yml)
[![Version](https://img.shields.io/github/v/release/tafarina-project/sompitra?label=Version)](https://github.com/tafarina-project/sompitra/releases)
[![Licence Apache 2.0](https://img.shields.io/badge/Licence-Apache_2.0-00745c)](LICENSE)

</div>

Beaucoup d'applications ne demandent à S3 que trois choses : déposer un fichier, le relire, le supprimer.
Sompitra fait ces trois choses, dans un seul service, avec un seul dossier à sauvegarder. Il garde les
fichiers et les rend intacts ; il ne fait rien d'autre. Il est écrit en Rust.

<p align="center">
  <img src="docs/marque/sompitra-fonctionnement.svg" width="720" alt="Animation. Déposer : l'application envoie un fichier, Sompitra contrôle son empreinte, l'écrit sur le disque, puis confirme. Relire : l'empreinte est contrôlée avant de rendre le fichier. Supprimer : le fichier est effacé du disque, puis la suppression est confirmée." />
</p>

> En malgache, *sompitra* est le silo où l'on garde la récolte.

> **Jeune** : première version en décembre 2026. Les essais couvrent les arrêts brutaux du service, le disque plein
> et les coupures de courant sur une machine virtuelle, avec ext4 et XFS. Un disque qui annonce avoir écrit sans l'avoir
> fait peut encore perdre des fichiers. Sauvegarder les objets, comme toute donnée que l'on ne peut pas recréer.

## Pour quel usage

**Il convient** à une application hébergée chez soi qui range des pièces jointes, des photos, des factures
ou des rapports, qui garde leurs clés dans sa propre base, et qui parle déjà S3 ou veut s'y préparer.

**Il ne convient pas** s'il faut lister les objets, envoyer de très gros fichiers en plusieurs parties,
donner des liens signés, servir des fichiers au public ou répliquer sur plusieurs machines. Prendre alors
un stockage S3 complet, comme [Garage](https://garagehq.deuxfleurs.fr/) ou
[Versity S3 Gateway](https://github.com/versity/versitygw).

Il a d'abord été écrit pour les pièces jointes de [Tafarina](https://github.com/tafarina-project/tafarina).
Il n'en dépend pas.

## Ce qu'il fait

- **Déposer, lire, supprimer** un objet, avec la signature AWS version 4 : un seau, une clé d'accès.
- **Ne confirmer que ce qui est sur le disque** : le fichier est synchronisé, puis renommé. Un dépôt coupé
  ne laisse rien, et l'objet qu'il remplaçait reste entier.
- **Ne jamais rendre un faux contenu** : l'empreinte SHA-256 est contrôlée au dépôt et avant chaque
  lecture. Un objet abîmé donne une erreur.
- **Tenir en peu de place** : une image de 1,3 Mo sans shell ni bibliothèque, un service sans privilège.

## Ce qu'il ne fait pas

Liste des objets, dépôt en plusieurs parties, liens signés, lecture partielle, métadonnées, versions, dépôts
et suppressions sous condition, plusieurs seaux ou clés, réplication, HTTPS. Une demande de ce genre reçoit
une erreur, presque toujours `NotImplemented`, tout comme un dépôt avec `Content-Encoding`,
`Content-Disposition` ou `Cache-Control`. Seuls sont ignorés, à la lecture, `If-None-Match` et
`If-Modified-Since` : l'objet est rendu en entier. Au dépôt, `Content-MD5` et `x-amz-checksum-sha256` sont
contrôlés ; les autres sommes, que les SDK ajoutent d'eux-mêmes, et la classe de stockage sont ignorées :
l'empreinte SHA-256 signée protège déjà le contenu. Le service parle HTTP : le garder sur un réseau interne,
ou derrière un proxy qui porte le HTTPS. Le HTTPS change la signature de certains clients : voir le [tableau
des clients](#brancher-une-application).

## Essayer

```bash
export CLE_SECRETE="$(openssl rand -hex 32)"    # à garder : l'application en a besoin
docker run -d --name sompitra --read-only --cap-drop ALL -v objets:/data -p 127.0.0.1:3900:3900 \
  -e SOMPITRA_BUCKET=fichiers -e SOMPITRA_ACCESS_KEY=mon-application -e SOMPITRA_SECRET_KEY="$CLE_SECRETE" \
  ghcr.io/tafarina-project/sompitra:v0.1.2
```

Puis, en Python avec boto3 :

```python
import os, boto3
from botocore.config import Config

s3 = boto3.client(
    "s3", endpoint_url="http://127.0.0.1:3900", region_name="us-east-1",
    aws_access_key_id="mon-application", aws_secret_access_key=os.environ["CLE_SECRETE"],
    config=Config(s3={"addressing_style": "path"}),
)
s3.put_object(Bucket="fichiers", Key="factures/2026/0042.txt", Body=b"bonjour", ContentType="text/plain")
print(s3.get_object(Bucket="fichiers", Key="factures/2026/0042.txt")["Body"].read())
s3.delete_object(Bucket="fichiers", Key="factures/2026/0042.txt")
```

## Brancher une application

Lui donner l'adresse du service, la région, le seau, les deux clés, et l'**adressage par chemin**
(`adresse/seau/clé`). Le corps d'un dépôt doit être signé en entier : ni envoi par morceaux signés, ni
`UNSIGNED-PAYLOAD`. Une lecture ou une suppression, qui n'a pas de corps, peut l'annoncer.

| Client | En HTTP | Derrière un proxy HTTPS |
|---|---|---|
| SDK AWS pour .NET | Éprouvé à chaque changement, avec `ForcePathStyle = true` et `UseChunkEncoding = false` | Mêmes réglages |
| SDK AWS pour JavaScript 3.1199 | Marche avec `forcePathStyle: true`. Donner le contenu en mémoire : un flux est refusé | Mêmes réglages |
| boto3 1.45 | `put_object`, `get_object`, `head_object` et `delete_object` marchent | Ajouter `payload_signing_enabled` (dans `s3`) et `request_checksum_calculation="when_required"` |
| SDK AWS pour Go v2, 1.119 | Marche avec `UsePathStyle: true`. Le contenu doit pouvoir être relu depuis le début, comme un `bytes.Reader` ; `manager.Downloader` ne marche pas, prendre `GetObject` | Dépôt refusé |
| SDK AWS pour Java 2.61 | Marche avec `forcePathStyle(true)`, `chunkedEncodingEnabled(false)` et `requestChecksumCalculation(WHEN_REQUIRED)` | Ajouter `PAYLOAD_SIGNING_ENABLED`, voir plus bas |
| AWS CLI 2.44 | `aws s3api put-object`, `get-object` et `head-object` marchent. `aws s3 cp` est refusé | Non essayé |
| rclone 1.76 | Refusé : passer par `sompitra import` et `sompitra export` | Non essayé |

En HTTPS, le SDK Java ne signe pas le corps de lui-même. Le lui demander à la création du client :

```java
var parDefaut = S3AuthSchemeProvider.defaultProvider();
builder.authSchemeProvider((S3AuthSchemeProvider) p -> parDefaut.resolveAuthScheme(p).stream()
    .map(o -> o.toBuilder().putSignerProperty(AwsV4FamilyHttpSigner.PAYLOAD_SIGNING_ENABLED, true).build())
    .toList());
```

Les outils d'envoi des SDK découpent les gros fichiers, ce qui est refusé. Relever leur seuil au-dessus de la
taille maximale d'un objet : `multipart_threshold` pour `upload_file` de boto3 (8 Mo par défaut), `partSize` pour
`Upload` en JavaScript et `PartSize` pour `manager.Uploader` en Go (5 Mo). Le même réglage de boto3 vaut pour
`download_file`, qui lit sinon les gros fichiers par morceaux.

> **Avec la v0.1.0 et la v0.1.1, ne pas lire par morceaux** : elles rendent l'objet entier à chaque morceau, et `download_file` de
> boto3 écrit alors, sans erreur, un fichier faux dès 8 Mo. Relever `multipart_threshold`, ou prendre `get_object`.

Un autre client peut convenir : l'essayer d'abord. Ce qui manque donne une erreur `NotImplemented`.

## Régler

| Réglage | Défaut | |
|---|---|---|
| `SOMPITRA_ACCESS_KEY` | obligatoire | Clé d'accès |
| `SOMPITRA_SECRET_KEY` | obligatoire | Clé secrète, 32 caractères au moins ; ou `SOMPITRA_SECRET_KEY_FILE`, un fichier qui la contient |
| `SOMPITRA_BUCKET` | `tafarina` | Nom du seau : en choisir un pour son application |
| `SOMPITRA_REGION` | `us-east-1` | Région attendue dans les signatures |
| `SOMPITRA_MAX_OBJECT_MB` | `100` | Taille maximale d'un objet |
| `SOMPITRA_DATA` | `/data` | Dossier des objets |
| `SOMPITRA_LISTEN` | `0.0.0.0:3900` | Adresse d'écoute |
| `SOMPITRA_REPORT_LISTEN` | aucune | Adresse du [rapport](#surveiller), par exemple `0.0.0.0:9100` |
| `SOMPITRA_CHECK_HOURS` | `0` | Heures entre deux relectures de tous les objets ; `0` : jamais, `168` : chaque semaine |
| `SOMPITRA_KEEP_DAYS` | `0` | Jours de [garde](#garder-des-sauvegardes-intactes) des objets déposés, 36500 au plus ; 0 : aucune |

| Commande | Effet |
|---|---|
| `sompitra` | Démarre le service |
| `sompitra verify` | Relit chaque objet et contrôle son empreinte |
| `sompitra export <dossier>` | Recopie chaque objet dans un fichier au nom de sa clé, que seul le compte qui exporte peut lire |
| `sompitra import <dossier>` | Service arrêté, range chaque fichier sous la clé de son chemin |
| `sompitra health` | 0 si le service répond et peut écrire ; aussi `GET /health` |

`export` puis `import` ne rendent pas tout : le type de contenu est perdu, et une clé avec un segment vide, `.` ou
`..` revient sous un autre nom (`a//b` devient `a/%/b`). Un objet dont le nom ne tient pas dans un dossier,
comme `a` quand `a/b` existe aussi, est signalé et non exporté. Pour déplacer ou sauvegarder, copier plutôt le dossier.

**Limites** : 512 connexions, dont 192 dépôts ou grandes lectures à la fois. Au-delà, une demande attend 30 secondes
au plus, puis reçoit `SlowDown` ; les petites lectures, `HEAD` et les suppressions passent quand même. Un client qui
n'avance plus pendant 30 secondes est coupé ; à 20 Ko par seconde, il ne l'est pas.

**En cas d'erreur 500 ou de connexion coupée pendant un dépôt**, l'ancien objet ou le nouveau peut être en place, jamais
un mélange des deux : renvoyer le dépôt.

**Sauvegarder** : copier le dossier des objets, même service en marche. Chaque fichier est complet ou
absent, et `sompitra verify` contrôle la copie. Depuis la 0.1.2, seuls le compte du service
(10001 dans l'image) et root peuvent lire ce dossier : lancer la sauvegarde avec l'un des deux.

## Surveiller

Avec `SOMPITRA_REPORT_LISTEN`, `GET /metrics` rend un rapport au format de Prometheus : requêtes par méthode et par
statut, durées, connexions, transferts en cours, place libre. Il ne contient aucune clé, mais **il est servi sans
signature** : garder cette adresse sur un réseau interne.

Avec `SOMPITRA_CHECK_HOURS`, le service relit tous les objets au démarrage puis à intervalle régulier, à 20 Mo par
seconde en moyenne. Un objet abîmé va au journal et dans `sompitra_objects_damaged` avant que quelqu'un le demande.
À surveiller : `sompitra_objects_damaged` au-dessus de zéro, `sompitra_disk_free_bytes` qui baisse, et les réponses
`5xx` de `sompitra_requests_total`. Surveiller aussi l'âge de `sompitra_check_end_time_seconds` : une relecture
interrompue, dite au journal, ne le met pas à jour. Un sous-dossier illisible compte pour un seul objet en défaut, quel
que soit le nombre d'objets qu'il contient : le journal le dit.

## Garder des sauvegardes intactes

Avec `SOMPITRA_KEEP_DAYS=30`, un objet déposé ne peut être ni supprimé ni remplacé pendant trente jours : la demande
reçoit `AccessDenied`. Un programme malveillant qui a volé la clé ne peut donc pas effacer les sauvegardes. Renvoyer
le même contenu, avec le même `Content-Type`, réussit sans repousser l'échéance.

L'échéance est écrite avec l'objet : changer ou retirer le réglage ne libère pas ce qui est déjà gardé, sauf un
objet que le disque ne sait plus relire, et n'allonge rien. Les objets déposés avant le réglage ne sont pas gardés. `sompitra import` lit aussi le réglage : le lui donner.

- **Un Sompitra réservé aux sauvegardes** : ne pas l'employer pour les fichiers d'une application qui doit pouvoir
  les supprimer, par exemple à la demande d'une personne.
- **Un nom nouveau à chaque sauvegarde**, avec la date : le même nom serait refusé.
- **Prévoir le disque** : rien ne se libère avant l'échéance, pas même ce qu'un voleur de clé aurait déposé.
- **Ce que la garde n'empêche pas** : root ou le compte du service peuvent effacer les fichiers, et avancer l'horloge
  de la machine libère les objets. Mettre ce Sompitra sur une autre machine que celle qu'il protège.
- L'échéance passée, l'objet reste : c'est à l'application de le supprimer.
- Tant que le réglage est en service, un objet abîmé dont l'échéance est illisible ne peut pas être supprimé.

## Garder une copie de secours sur un second serveur

Un Sompitra n'utilise qu'un disque, sur une seule machine. `rsync` 3.2.4 ou plus peut tenir une copie à jour ailleurs,
service en marche. Sur le serveur principal, en root, à intervalle régulier :

```bash
D=/srv/sompitra    # le dossier des objets, ici le même sur les deux serveurs ; y créer « tmp » sur le second
[ -e $D/lock ] && ssh secours "[ ! -e $D/lock ]" && \
  rsync -a --numeric-ids --delete --fsync --modify-window=-1 --temp-dir=tmp --exclude=/tmp --exclude=/lock $D/ secours:$D/
```

- `[ -e $D/lock ]` évite de vider la copie quand le disque principal n'est pas monté.
- `ssh secours "[ ! -e $D/lock ]"` arrête la copie dès que Sompitra a démarré sur le second serveur. Sans cela, l'ancien
  serveur principal, une fois rallumé, **effacerait les dépôts faits depuis le relais**.
- `--modify-window=-1` est **indispensable** : sans lui, `rsync` manque un objet remplacé dans la même seconde par
  un autre de même taille.
- Le code 24, « file has vanished », est normal : un objet a été supprimé pendant la copie.

Sur le second serveur, laisser Sompitra arrêté et lancer `sompitra verify` de temps en temps. Pour prendre le relais :
arrêter le premier service et la copie en cours, démarrer Sompitra sur le second avec les mêmes clés, puis y envoyer
l'application. **Les dépôts faits depuis la dernière copie sont perdus.** Ce n'est pas une sauvegarde : une
suppression par erreur est copiée aussi.

Pour revenir au premier serveur : arrêter les deux services, lancer sur le premier la même commande `rsync` dans l'autre
sens (`secours:$D/ $D/`, sans les deux contrôles), y démarrer Sompitra, puis effacer `lock` sur le second pour que
les copies reprennent.

## Reprendre les fichiers d'un autre stockage

Copier le seau dans un dossier, par exemple avec `rclone copy`, puis le ranger avant de démarrer le
service. Le dossier doit être lisible par l'utilisateur 10001.

```bash
docker run --rm -v objets:/data -v "$PWD/reprise":/reprise:ro \
  ghcr.io/tafarina-project/sompitra:v0.1.2 import /reprise
```

## Vérifier, construire et éprouver

```bash
gh attestation verify oci://ghcr.io/tafarina-project/sompitra:v0.1.2 --repo tafarina-project/sompitra
```

```bash
docker build -t sompitra .
cargo test
cargo build --release
python3 essais/robustesse.py target/release/sompitra
docker build -t sompitra-coupure -f essais/coupure/Dockerfile essais
docker run --rm -v "$PWD/target/release/sompitra:/sompitra:ro" sompitra-coupure ext4 5
dotnet run --project essais/sdk-dotnet -- http://127.0.0.1:3900 <clé d'accès> <clé secrète>
```

Les choix et leurs raisons : [docs/decisions](docs/decisions).

Signaler une faille : [SECURITY.md](SECURITY.md), jamais dans une issue publique.

## Licence

[Apache 2.0](LICENSE).

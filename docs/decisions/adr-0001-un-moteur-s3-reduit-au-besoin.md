# ADR-0001 — Un moteur S3 réduit au besoin de Tafarina

- **Date** : 2026-12-29
- **Statut** : accepté
- **Décideur** : Leipa

## Contexte

Tafarina garde ses pièces jointes dans un stockage compatible S3, Garage en référence. Elle n'en
utilise que trois opérations : déposer, lire et supprimer un objet, dans un seau, avec une clé. Garage
sait aussi répliquer sur plusieurs sites, dédupliquer, servir des sites et administrer des seaux ; il
demande en échange un agencement de nœuds, un secret RPC et une base de métadonnées à sauvegarder avec
les données.

## Décision

1. **Un moteur à part, réduit à ce besoin**, écrit en Rust. Tafarina ne change pas : elle parle S3, et
   tout autre stockage compatible reste possible.
2. **Un fichier par objet, qui porte sa propre description.** Pas de base de métadonnées : un objet et sa
   description ne peuvent pas diverger, et sauvegarder revient à copier un dossier. Le nom du fichier est
   l'empreinte de la clé, donc aucune clé ne peut désigner un autre endroit du disque.
3. **Un dépôt confirmé est sur le disque.** Fichier synchronisé, renommé, dossier synchronisé, puis
   réponse. C'est plus lent qu'une écriture en mémoire ; une pièce jointe est souvent une preuve.
4. **Le contenu est contrôlé avant d'être rendu**, ce qui demande de lire l'objet deux fois. Un objet
   abîmé donne une erreur nette plutôt qu'un faux fichier.
5. **Refuser ce qui n'est pas pris en charge** au lieu de l'ignorer, pour qu'aucun client ne croie obtenir
   un effet absent.
6. **La signature AWS version 4 est écrite ici**, éprouvée par les exemples publiés par AWS et par le SDK
   .NET. La bibliothèque s3s couvre tout le protocole S3, mais elle se dit expérimentale et apporterait
   une surface bien plus grande que le besoin.
7. **Licence Apache 2.0**, pour que tout produit puisse le livrer, propriétaire compris.

## Conséquences

- Ce moteur garde des fichiers que l'on ne peut pas toujours recréer : ses défauts sont à notre charge,
  et la signature comme l'écriture doivent rester éprouvées à chaque changement.
- Un seul service par dossier, un seul disque : la disponibilité est celle de la machine. Qui veut de la
  réplication garde Garage ou un autre stockage S3.
- Il reste un service de plus à côté de l'API.

## Alternatives envisagées

- **Garder Garage**, déjà en Rust et sobre : rien à écrire, mais une mise en service et des montées de
  version pensées pour une grappe, et une licence AGPL qui gêne un produit propriétaire.
- **Versity S3 Gateway** (Apache 2.0) : un fichier par objet et aucun code à écrire, le choix le plus
  simple si l'on ne tenait pas à un moteur à soi.
- **Un volume monté dans l'API** : aucun service de plus, mais lie l'API à un disque (ADR-0020 de Tafarina).

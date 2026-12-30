# ADR-0003 — Garder les objets jusqu'à une échéance

- **Date** : 2026-12-30
- **Statut** : accepté
- **Décideur** : Leipa

## Contexte

Une sauvegarde déposée avec une clé peut être effacée avec la même clé. Qui prend la machine sauvegardée prend aussi
la clé : il efface les sauvegardes, puis chiffre les données. S3 répond par Object Lock, qui demande des versions, une
rétention par objet et des droits distincts.

## Décision

1. **Un seul réglage, pour tout le service** : `SOMPITRA_KEEP_DAYS`. Aucune demande S3 ne peut le changer ni le
   contourner. Par défaut, rien n'est gardé.
2. **L'échéance est écrite dans la fiche de l'objet**, au dépôt. Elle vaut même si le réglage est retiré ou perdu.
3. **Ni suppression ni remplacement avant l'échéance** : `AccessDenied`. Un même dépôt renvoyé réussit sans la
   repousser, car un client renvoie quand la réponse s'est perdue.
4. **Dans le doute, garder** : quand le réglage est en service, un objet à la fiche illisible ne se supprime pas.
5. **Un verrou par dossier d'objets**, 256 en tout : le contrôle de l'échéance et le changement ne se séparent pas.

## Conséquences

- La garde protège d'une clé volée, pas de l'administrateur de la machine ni d'une horloge avancée.
- Une clé volée peut remplir le disque, et rien ne s'efface avant l'échéance.
- Une suppression exigée par la loi attend l'échéance : ce réglage est pour des sauvegardes, pas pour les pièces
  jointes de Tafarina.
- Une version antérieure de Sompitra lit ces objets, mais ne respecte pas leur échéance : ne pas y revenir.

## Alternatives envisagées

- **Object Lock de S3** : des versions et des droits que Sompitra n'a pas, pour un besoin qu'un réglage couvre.
- **Une seconde clé, qui ne peut que déposer** : elle empêche la suppression, mais pas le remplacement.
- **L'attribut immuable du système de fichiers** : il demande un privilège que le service n'a pas.

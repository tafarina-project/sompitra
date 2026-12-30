# Politique de sécurité

## Signaler une vulnérabilité

**N'ouvrez pas d'issue publique.** Utilisez le signalement privé de GitHub : onglet **Security**, puis
**Report a vulnerability** ([lien direct](https://github.com/tafarina-project/sompitra/security/advisories/new)).

Indiquez la version ou le commit concerné, les étapes pour reproduire et les conséquences que vous estimez.
Vous recevrez un accusé de réception sous 7 jours. Le correctif et l'avis de sécurité sont publiés ensemble ;
votre nom y figure si vous le voulez.

## Versions suivies

Les correctifs vont sur la branche `main` et sortent avec la version suivante. Les versions plus anciennes
n'en reçoivent pas.

## Ce qui est une faille

- Lire, écrire ou supprimer un objet sans la clé secrète.
- Arrêter ou bloquer le service sans la clé secrète, avec peu de requêtes ou peu de débit.
- Supprimer ou remplacer par S3 un objet gardé, avant son échéance.
- Sortir du dossier des objets, ou recevoir un contenu qui n'est pas celui qui a été déposé.

## Ce qui est connu et voulu

- Le service parle HTTP, sans chiffrement : le garder sur un réseau interne, ou derrière un proxy HTTPS.
- Il n'y a qu'une clé. Qui la possède peut tout lire, tout supprimer, sauf les objets gardés, et occuper
  toutes les connexions.
- Les objets ne sont pas chiffrés sur le disque. Depuis la 0.1.2, seuls le compte du service et root
  peuvent les lire.

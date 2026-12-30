# ADR-0002 — Un rapport et une relecture régulière

- **Date** : 2026-12-30
- **Statut** : accepté
- **Décideur** : Leipa

## Contexte

Le service dit seulement s'il répond et s'il peut écrire. Rien ne montre une hausse des erreurs, des réponses lentes ou
un disque qui se remplit. Un objet abîmé ne se découvre qu'au moment où quelqu'un le demande, parfois après que les
sauvegardes saines ont été effacées.

## Décision

1. **Un rapport au format texte de Prometheus**, écrit ici : le format est simple et ne justifie pas une bibliothèque.
2. **Sur une adresse à part, fermée par défaut.** Il est servi sans signature, comme l'attendent les outils de
   surveillance ; il ne contient donc ni clé d'accès, ni nom d'objet.
3. **Une relecture de tous les objets à intervalle réglable, arrêtée par défaut**, à débit limité. Elle signale et ne
   répare pas : le service n'a pas d'autre exemplaire.
4. **Un objet abîmé ne rend pas le service malade** : `/health` reste bon, sinon un orchestrateur redémarrerait sans
   fin un service qui sert très bien les autres objets.

## Conséquences

- Une dépendance directe de plus, `rustix`, pour lire la place libre sans code non sûr.
- Le nombre d'objets n'est connu qu'après une relecture : le compter autrement demanderait un état à tenir à jour.

## Alternatives envisagées

- **Le rapport sur l'adresse du service** : un port de moins, mais des chiffres internes donnés à tout inconnu.
- **Laisser `sompitra verify` à une tâche planifiée** : toujours possible, mais il lit à pleine vitesse et son
  résultat ne va dans aucune surveillance.

# Conditions d’ouverture de la console

Proposition de recette défensive pour les lots 4, 8, 16, 18, 22 et 24. Ces tests restent à réaliser dans un environnement isolé avec des identités et des données de test. Ils n’établissent aucune compromission. Les références du chapitre 14 décrivent le modèle de sécurité de la révision examinée.

## Pouvoirs à déléguer

| Action | Lecteur du namespace | Opérateur délégué | Responsable plateforme | Propriétaire GitOps |
|---|---|---|---|---|
| Agrégats et carte | Périmètre accordé | Idem | Périmètres explicitement accordés | Selon rôle de lecture |
| Détails et exports | Permission distincte | Permission distincte | Permission distincte | Permission distincte |
| Prévisualiser une mutation | Non | Dans son périmètre | Dans son périmètre | Manifeste de proposition |
| Changer le mode à chaud | Non | Ressource déléguée avec durée | Ressource déléguée | Par livraison Git |
| Injection, RBAC, certificats | Non | Non | Procédure plateforme | Selon dépôt et approbation |

L’affichage et l’autorisation serveur suivent la même politique. Une identité de la plateforme n’hérite pas automatiquement du droit de lire des corps. Pour une liaison entre deux périmètres, projeter uniquement les informations autorisées côté appelant. La carte, l’historique et les exports appliquent le même filtrage.

## Recette fonctionnelle à automatiser en Rust

| Priorité | Situation normale à simuler | Résultat et preuve attendus |
|---|---|---|
| P0 | Deux lecteurs distincts suivent des services homonymes dans des namespaces différents. | Résultats, cache, abonnement et export limités à chaque portée. Journal de décision d’accès avec sujet, action, ressource et décision. |
| P0 | Une délégation expire en cours de consultation. | Arrêt du flux et invalidation de la vue. Nouvelle autorisation obligatoire. Journal sans données de trafic confidentielles. |
| P0 | Git et un opérateur demandent une modification de la même configuration. | Le propriétaire détermine le chemin. Pour Git, seule une proposition est générée. Pour une délégation, vérification de version et refus des écritures périmées. |
| P0 | Un changement limité à dix pods est prévisualisé, puis l’inventaire passe à douze. | Afficher le nouvel impact et redemander une décision. Journaliser ancienne et nouvelle révision, justification et échéance. |
| P0 | Une capture contient un marqueur de test dans un attribut confidentiel. | Marqueur absent des métriques, traces, journaux, captures persistées et exports après masquage. Contrôler aussi les erreurs et la purge. |
| P0 | Un pod attendu reste sans proxy ou sans accusé durant un tir. | Suspension du verdict d’isolement. Mesure indépendante des sorties et résultat durable par exécution. |
| P0 | Une règle d’admission indispensable à la délégation Gateway est indisponible. | Diagnostic d’installation explicite. Maintien de la lecture restreinte et blocage de l’activation dépendante jusqu’au rétablissement vérifié. |
| P1 | Rotation planifiée des identités sur plusieurs versions de sidecars. | Session authentifiée observée, bascule contrôlée et date d’expiration visible. Aucune rétrogradation en clair sous politique stricte. |
| P1 | Une session longue survit à la mise à jour de la politique. | Indiquer la génération et le statut réel de la session. Documenter le drainage. Les nouvelles connexions suivent la politique en vigueur. |
| P1 | La chaîne de télémétrie perd des événements pendant un changement. | État partiel visible. Les historiques d’audit restent consultables indépendamment. Les opérations sensibles nécessitant une preuve sont suspendues. |

## Décision de livraison

Avant la première écriture depuis la console, présenter une revue des autorisations rendues par profil, la démonstration des refus attendus, une preuve de réversibilité et le journal expurgé. Les contrôles mTLS sont une étape distincte. Un cadenas suppose une session vérifiée pour le saut concerné. Dans le doute, afficher « état inconnu » avec la dernière observation.

Conserver pour chaque scénario la version des composants, l’identité de test pseudonymisée, la portée, le résultat attendu, le résultat observé, les horodatages et la référence de preuve. Les actions de lecture, modification, expiration et restauration doivent partager un identifiant de changement quand elles concernent la même opération.

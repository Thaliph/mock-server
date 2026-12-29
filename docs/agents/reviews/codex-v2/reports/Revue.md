# Mimic • Revue produit et technique

## 01 · Les décisions avant la prochaine livraison

**Le premier correctif porte sur la carte déjà fusionnée.** Une seule autorité peut représenter plusieurs destinations. Sur le calcul de [main 577b688](https://github.com/Thaliph/mock-server/tree/577b68804ed11e6d8630b8a2c6c8346a43514a35), 100 appels et 7 erreurs deviennent 200 appels et 14 erreurs. Le taux reste à 7 %. Toute évaluation fondée sur le volume est alors trompeuse.

| Décision proposée | Pourquoi | Condition de sortie |
|---|---|---|
| P0 · Conserver les volumes | Le graphe peut attribuer tous les appels à chaque cible plausible. | Test rouge fourni, somme des poids conservée, ambiguïté explicite et historique stable. |
| P0 · Séparer mode et isolement | Un proxy en mock peut encore autoriser des sorties. Des pods peuvent manquer. | Convergence des UID et preuve aval continue, ou blocage du verdict. |
| P0 · Requalifier la Gateway | Le test de 512 connexions échoue dans le laboratoire. | Mesures isolées, résultat par phase et cgroup dédié. |
| P0 · Corriger le premier démarrage | La recette proposée utilise une RC dont les options diffèrent. | Installer le tag du guide et obtenir les cibles et panneaux annoncés. |
| P1 · Relier chaque réponse au bon trajet | Le mode, la destination logique et le dernier saut sont différents. | Une route mène au log, à la tentative et à la preuve de réception si disponible. |

**Ce que j’autoriserais.** Démonstration isolée, diagnostic en lecture et collecte minimale des signaux techniques. Je bloquerais toute mention « tir isolé » sans contrôle indépendant et toute activation générale des corps capturés sur une plateforme partagée.

**Périmètre.** Revue du 28 décembre 2026. RC1 1421edf, audit initial af17598 puis d8f2eb9 et 577b688. Les branches et PR évoluent. Toutes les conclusions ci-dessous restent attachées aux versions citées. Aucun changement publié sur GitHub.

## 02 · Ce qui a réellement été vérifié

| Exécution | Résultat et portée |
|---|---|
| Audit initial, af17598 | 240 tests ciblés réussis. La suite core initialement incomplète s’est terminée avec 1 342 réussites, 0 échec et 0 ignoré. Le journal complet est joint. |
| [PR 999](https://github.com/Thaliph/mock-server/pull/999), b8b5966 | 15 suites sidecar, 219 réussites et 1 échec. Les quatre cas de mesh_fallback passent. GW-19 échoue. Les suites recoupent les tests initiaux et ne doivent pas être additionnées. |
| Carte et segmentation | Le test d’intégration ajouté sur 577b688 échoue à 200/14 au lieu de 100/7. Dix cas du calcul de carte exécutés en Rust. Dix-neuf segments comparés sur les règles avant et après #960. L’essai des autorités utilise un snapshot construit localement. |
| Chart | 14 variantes de rendu sur la base de départ et chacune des propositions #964 et #1000, soit 42 combinaisons. Échecs de validation intentionnels compris. Cas séparés sur l’archive RC1 et les PR combinées. |
| Grafana et Prometheus | Grafana OSS 13.3.2, Prometheus 3.16.0. Dix dashboards chargés, 84 expressions évaluées sur deux clusters simulés. Huit règles chargées et évaluées. Les captures représentent des signaux synthétiques. |
| Contrôle négatif | Relecture statique des deux expositions OpenMetrics réelles du premier laboratoire. 26 panneaux sur 84 ont au moins une valeur finie. Un instantané répété ne reproduit aucun débit réel. |
| Prototype | Six tests Rust de présentation et quinze tests de contrat autonomes passent. Dix écrans ouverts et capturés. Ces tests vérifient la proposition. |

**Limites.** La machine dispose de deux CPU de quota. Aucune campagne Kubernetes, Operator, VM ou comparaison de débit équitable avec Istio ou Linkerd n’a été exécutée. Le contrôle négatif Compose initial avait la redirection désactivée. Les chronos du proxy proviennent de tests locaux non optimisés. Vérifier les profils de production avant tout dimensionnement.

## 03 · Carte — qui demande, qui reçoit, qui répond ?

L’appelant demande une autorité HTTP. Le proxy voit aussi une adresse d’origine, choisit éventuellement une route, tente un backend et peut répondre localement. Une réponse HTTP 200 ne départage aucune de ces possibilités. L’interface doit conserver ces faits séparément.

| Cas Rust | Sortie observée sur la logique de #961 | Attendu |
|---|---|---|
| IP de pod simple ou Host localhost avec une seule origine | Service api identifié | Conserver ce progrès et afficher le niveau de confiance. |
| Deux origines connues pour localhost | api et cart reçoivent chacun 100 appels et 7 erreurs | Un seul groupe ambigu de 100 et 7, jusqu’à ventilation fiable. |
| Origine interne et adresse inconnue | Tout le poids va à api | Afficher la part non attribuable, sans répartition inventée. |
| Rapport homonyme | La cible passe de svc:demo/api à dep:demo/api | Conserver le Service tant que la relation propriétaire manque. |
| Port 9999 sur un endpoint 8080 ou IP partagée | api est retenu | Tenir compte du port, des candidats et de la validité temporelle. |
| Même appel, réutilisation de l’IP | La cible historique passe de api à cart | Épingler une identité datée. |
| ghost.demo.svc.invalid ou Host et origine contradictoires | Service fantôme ou priorité à l’autorité | Montrer demandé, observé et conflit. |

**Décision de conception.** Le Service demandé reste un nœud logique. Un pod identifié doit être rattaché à son propriétaire à l’heure de l’appel. Pour un Deployment, suivre Pod → ReplicaSet → Deployment par UID. Le RBAC documenté ne donne pas accès aux ReplicaSets. Évaluer un index minimal, une identité déjà validée ou une information portée à l’injection. En l’absence de preuve, rester au Service ou au pod.

[Calcul des arêtes](https://github.com/Thaliph/mock-server/blob/577b68804ed11e6d8630b8a2c6c8346a43514a35/crates/mimic-core/src/ui/map.rs#L288-L397) · [Rapport par autorité](https://github.com/Thaliph/mock-server/blob/577b68804ed11e6d8630b8a2c6c8346a43514a35/crates/mimic-controller/src/ui.rs#L829-L860) · preuves/sonde957.ndjson.

## 04 · Les flèches de débit

**Sur la carte, le sens de référence est toujours celui du proxy appelant.** Une flèche verte montre les octets envoyés vers Tata. La bleue indique le retour vers Toto. Violet termine sur le mock local. Un refus coupe la branche avant le backend. La couleur est doublée par la forme, le texte et une légende.

| Sur 60 secondes | Envoi | Retour | Ce que l’on peut affirmer |
|---|---:|---:|---|
| 2 400 appels réels | 960 000 octets | 6 480 000 octets | 128 kbit/s et 864 kbit/s. 60 réponses 5xx donnent 2,50 %. |
| 600 réels et 1 800 locaux | 240 000 | 1 620 000 | 32 et 216 kbit/s avec les tailles de cet exemple. Mesurer les volumes, sans extrapoler depuis le nombre de pods. |
| Mock total ou refus local | 0 vérifié | 0 vérifié | Aucun octet distant pour ces nouvelles décisions. Les autres flux et les connexions ouvertes restent suivis. |
| Rapport manquant | — | — | Dernier contact horodaté, animation arrêtée, aucune extrapolation. |

**Calcul.** Débit décimal = 8 × variation des octets / (1 000 × secondes). Appliquer le taux par série avant la somme pour traiter les redémarrages. Afficher la fenêtre, la fraîcheur et le point de mesure. Le prototype illustre les corps HTTP. Mesurer séparément octets réseau, payload, en-têtes, tunnel et TLS.

**Disponible.** [red.rs](https://github.com/Thaliph/mock-server/blob/577b68804ed11e6d8630b8a2c6c8346a43514a35/crates/mimic-sidecar/src/red.rs#L235-L256) expose mimic_proxy_bytes_total par direction, protocole et flow. Un total par workload est utile. Ce compteur ne désigne aucune arête. Les flux longs peuvent être comptabilisés tardivement. Ne pas animer une série sans flux attribuable.

**À développer.** Un compteur borné par cible logique et sens, une catégorie inconnue, un budget de cardinalité et des incréments périodiques pour les flux longs. Compter une requête logique une fois. Les tentatives, copies et octets supplémentaires doivent garder leur propre ventilation. Conserver les UID, adresses, trace_id et identifiants de tir dans les événements à durée limitée.

## 05 · Le contrôleur comme poste d’observation

La comparaison la plus utile pour le graphe Istio est [Kiali](https://kiali.io/docs/features/topology/). Pour l’enquête, reprendre le parcours de Kibana avec filtres, chronologie et détail. L’écran initial doit expliquer immédiatement si le contrôleur voit les bonnes ressources, si la configuration a convergé et si les données suffisent.

| Étape | Information affichée | Diagnostic si elle manque |
|---|---|---|
| 1. Intention | Git ou API, génération, portée, mode, auteur, durée et exceptions | Conflit de propriétaires ou politique ambiguë. |
| 2. Inventaire | Dernier sync complet, erreurs de watch, UID attendus, EndpointSlices, Gateway et routes | État non synchronisé. Une absence de changement n’est pas à elle seule une panne. |
| 3. Calcul | Dernière vue produite, règles acceptées, durée, taille, omissions | Vue partielle ou règle rejetée. |
| 4. Diffusion | Révision et âge par pod, dernier 200 ou 304, erreurs de pull | Écart entre souhaité et reçu. L’API prête ne suffit pas. |
| 5. Exécution | Décision du proxy, destination, résultat terminal, nouvelle tentative, preuve distante | Distinguer réponse locale, relais, repli et inconnu. |
| 6. Retour | Dernier push, refus, rapport tronqué, écriture Valkey, dernière collecte et logs perdus | Dégrader la confiance de la fenêtre. |

**Architecture Rust proposée.** Séparer le calcul des vues de trafic du service des écrans. Produire des instantanés immuables par périmètre et version, limiter le nombre de calculs concurrents et partager un même calcul entre lecteurs autorisés. Utiliser un ETag et des deltas bornés. Ne reconnecter le navigateur qu’à son périmètre autorisé. Le rendu HTML, SVG et CSS joint est généré en Rust et fonctionne hors ligne.

**Écriture.** Les préférences sont locales. Pour GitOps, afficher le diff puis exporter le manifeste. Pour une ressource explicitement déléguée, exiger RBAC, dry-run, version attendue, confirmation de portée, audit et retour arrière. Bloquer les doubles propriétaires. Les réglages Helm, l’injection et le redémarrage ne sont pas assimilables à un changement de mode à chaud.

## 06 · Discovery, mock et preuve d’isolement

**Un écran par service doit répondre à deux questions.** Dans quel mode fonctionne chaque proxy ? Que s’est-il réellement passé sur chaque dépendance ? Un voyant global « mock » ne décrit ni la fidélité des réponses ni les exceptions.

| Niveau | Mesure principale | Piège à éviter |
|---|---|---|
| Population | UID éligibles, exclus, sans proxy, injectés, prêts, mode confirmé et collectés | Le remplacement d’un pod peut conserver le même nombre de réplicas. |
| Capture | Observés, retenus, remplacés, opaques, refusés et tronqués par étape | Les décisions de conservation ne donnent pas le stock de contrats. |
| Fidélité | exact, endpoint, fallback et miss, version du contrat et couverture pondérée | Un miss n’établit pas à lui seul un refus ou un relais. |
| Exécution | Réponses locales, refus, sorties réelles, exceptions, TCP, miroirs et en-vol | Ne jamais additionner connexions et requêtes. |
| Verdict | Réel interdit, preuve incomplète ou isolement démontré sur le périmètre | Le statut terminé ne vaut pas autorisation de promotion. |

**Exemple.** Un tir reçoit 100 résultats/s. Il contient 19 réponses 2xx, une 5xx et 80 refus. La consigne est de 105/s avec 5 échéances ratées. Le taux de refus atteint 80 %, le taux de 5xx sur réponses HTTP atteint 5 % et seules 20 % des issues contribuent ici à la latence. La vue doit afficher ensemble ces dénominateurs. Le taux de succès métier dépend des assertions du scénario.

**Activation.** Le label d’injection au namespace existe. Un pod non équipé doit être recréé. Proposer une découverte minimale des liens sans corps sur les proxys inscrits. La capture complète reste bornée par durée, politique de données, budget et exception par workload. L’expiration doit être locale et survivre à une perte du contrôleur. Aucun mock global implicite.

**Règle de décision.** Sortie interdite constatée → échec. Sinon, événement manquant, absence de témoin, pas de trafic ou population instable → inconnu. La promotion exige un verdict positif sur toutes les conditions. Contrôler le tir du préchauffage au drainage final. Voir rust/decisions.rs.

## 07 · Gateway, HTTPRoute et politiques réseau

**La Gateway est un premier saut à part entière.** Afficher GatewayClass → Gateway → listener → HTTPRoute et parent → règle → backendRef → Service → endpoint. La vue d’entrée et celle des routes internes avec parent Service doivent être liées. Leur sémantique diffère.

| Cas | Lecture et test |
|---|---|
| Gateway Programmed | Un déploiement disponible et une adresse ne démontrent pas le passage de la route. Vérifier le listener, le certificat et une requête témoin. |
| Accepted vrai, ResolvedRefs faux | Afficher le parent, le motif et la génération. allowedRoutes contrôle le rattachement. Un backend inter-namespace exige un ReferenceGrant adapté. |
| Aucune règle applicable | Montrer le 404 no-route de la Gateway séparément du 404 applicatif. |
| Répartition | Comparer les poids au trafic réellement observé par cible. Séparer retries et miroirs. Donner la taille de l’échantillon avant toute alerte. |
| Certificat | Distinguer chargé, absent, invalide et périmé. Séparer terminaison HTTPS et sécurité de la liaison suivante. |

**Circuit breaker déjà présent.** [Mesh.md](https://github.com/Thaliph/mock-server/blob/577b68804ed11e6d8630b8a2c6c8346a43514a35/docs/wiki/Mesh.md#L392-L416) décrit maxRequests par pod appelant et Service backend. Trois appelants à 20, 7 et 9 sur 20 donnent 36/60. Un appelant est pourtant saturé. Un 503 breaker-open est synthétique. Un retry et un repli restent dans le slot. Distinguer surcharge locale et éjection d’un endpoint. Les flux longs occupent des slots.

**Quota métier à décider.** Les limites de l’API du contrôleur et la concurrence du mesh ne définissent pas un quota HTTP par route. Décider identité, portée locale ou distribuée, fenêtre, rafale, coût et comportement dégradé. Le 429 du dessin est une proposition. Détailler admis, refusés, durée d’attente et cause. Un refus local doit avoir zéro tentative amont.

[Contrat Gateway](https://github.com/Thaliph/mock-server/blob/577b68804ed11e6d8630b8a2c6c8346a43514a35/docs/wiki/Gateway.md#L215-L275) · [Gateway API](https://gateway-api.sigs.k8s.io/api-types/httproute/).


## 08 · Les dix dashboards à livrer

Sur la page d’accueil, conserver quatre indicateurs, une carte et les exceptions qui demandent une décision. Les dix vues Grafana constituent le deuxième niveau. Les détails d’un appel ou d’un tir appartiennent aux événements et au résumé durable.

| Vue | Indicateurs prioritaires | Première action |
|---|---|---|
| 01 Diagnostic | Cibles joignables et connues, modes, pertes de logs, vue et replis via 03 | Trouver le proxy ou la source absente. |
| 02 Flux | Débit HTTP, 5xx, échecs sans réponse, kbit/s et p95 | Distinguer erreurs amont et coût du proxy. |
| 03 Résilience | Tentatives, copies, replis, retries, éjections et fautes | Lire la décision et la politique associée. |
| 04 Discovery | Capture, corps opaques, refus, push, mémoire et pertes | Vérifier les contrats avant promotion. |
| 05 Mock | Part exacte, fallback, miss, relais et âge de snapshot | Chercher les sorties non prévues. |
| 06 Charge | Consigne, résultats, 2xx, refus, manqués, p95 et couverture | Ouvrir le résultat durable du tir. |
| 07 Contrôle | Webhook, lectures, omissions, reconstruction, estimation des pods | Vérifier watches et statut par UID. |
| 08 Signaux | Scrape, CPU, RSS, pertes stdout, remises à zéro | Rechercher l’étape qui perd l’information. |
| 09 Gateway | Collecte, réconciliation, TLS, codes par hôte et p95 | Ouvrir le parent, le listener et le backend. |
| 10 Valkey | PING, exporter, écriture, mémoire, évictions et refus | Distinguer instrumentation et pression réelle. |

**Révision des premières maquettes.** Huit des 24 KPI sont disponibles dans le périmètre précisé, onze sont partiels, cinq exigent des données supplémentaires. Le fichier KPI-initiaux-24.csv conserve ces distinctions. Le catalogue des 84 panneaux indique unité, formule PromQL et interprétation. L’absence de résultat demeure visible. Aucune conversion automatique en zéro.

## 09 · Helm, Prometheus et Grafana

**Première surprise.** La recette de [#964](https://github.com/Thaliph/mock-server/pull/964) et la branche [#1000](https://github.com/Thaliph/mock-server/pull/1000) ciblent la RC1 publiée. Sur son archive, le rendu par défaut ne contient aucun dashboard. Avec les deux options explicites, il en contient cinq. Garder les options jusqu’à la publication du changement.

```bash
helm template mimic oci://ghcr.io/thaliph/charts/mimic \
  --version 1.0.0-beta.1.rc.1 -n mimic-system \
  --set monitoring.prometheus.enabled=true \
  --set monitoring.grafana.enabled=true
```

| Profil | Déploiement recommandé | Vérifications |
|---|---|---|
| Démo | Stack embarquée, pas de deuxième collecte implicite | Cibles visibles, trafic témoin, mode none cohérent. |
| Plateforme équipée | Prometheus et Grafana intégrés désactivés. Monitors et dashboards selon le profil | Vérifier sélecteurs de l’Operator, droits de découverte, politiques de chaque namespace, datasource et cluster. |
| GitOps hors cluster | Choisir explicitement les monitors et fournir les deux secrets existants si la stack est créée | Comparer deux rendus et vérifier les versions des CRD sur la cible. |

**#1000 au commit 1124429.** Les deux gardes #978 et #979 fonctionnent. Avec notre profil externe, Helm rend 1 ServiceMonitor et 4 PodMonitors portant le bon label, dont une Gateway sur edge. Le champ matchLabels suggéré sous PodMonitor.spec.namespaceSelector n’est pas défini par le [type Operator](https://github.com/prometheus-operator/prometheus-operator/blob/main/pkg/apis/monitoring/v1/types.go). Employer any=false et matchNames. La sélection des objets Monitor et celle des namespaces à collecter sont deux opérations différentes.

**Intégration.** #964 seule correspond au golden de référence. Ajouter les fichiers des dashboards #997 ou #998 le modifie. Régénérer après rebase et tester l’ensemble. La présence d’une CRD ne prouve ni la sélection de l’objet ni la collecte. Vérifier les targets et les séries récentes. L’instance Grafana embarquée désactive notamment Loki, Tempo et Elasticsearch dans _grafana.tpl. Utiliser un Grafana existant ou des liens contextualisés si ces outils sont requis.

## 10 · Contre-expertise des changements en cours

| Référence examinée | Progrès vérifié | Réserve avant clôture |
|---|---|---|
| [#960](https://github.com/Thaliph/mock-server/pull/960) · b3e533d | Les identifiants courts visés deviennent des paramètres. | FEATURE1, FEATURE2 et CHECKOUT2 changent aussi de classe. Prévoir exceptions, contrat prioritaire et aperçu de fusion. |
| [#961](https://github.com/Thaliph/mock-server/pull/961) · 8d8ec4d | IP d’EndpointSlice et origine simple reconnues. | Corriger le double compte présent après fusion et refuser les rapprochements ambigus. |
| [#962](https://github.com/Thaliph/mock-server/pull/962) et [#963](https://github.com/Thaliph/mock-server/pull/963) | Réception stricte sur main. Proposition de jointure pod et vue format 2 dans la PR. | Afficher identité prête, tentative TLS et session vérifiée séparément. Prouver la convergence du watch pods indépendamment de readyz. |
| [#997](https://github.com/Thaliph/mock-server/pull/997) · d687be9 | La séparation none et discovery et le group_left fonctionnent sur le jeu contrôlé. | Même nom shop/toto sur deux clusters. Le panneau non filtré donne 3/4 cibles, dev seul 2/3. Le ratio de fautes mélange 1 % et 4,76 %. |
| [#998](https://github.com/Thaliph/mock-server/pull/998) · 4a90b1e | Avertissement de transport clair et nouveau statut exporter. | L’introduction garantit encore l’absence d’appel réel. max(up) vaut 1 pour deux cibles à 0 et 1. Ajouter état désiré et nombre de cibles manquantes. |
| [#999](https://github.com/Thaliph/mock-server/pull/999) · b8b5966 | Décision HTTP explicite. Sépare endpoint, repli sur vue ancienne avec connexion ouverte et relais sur nouvelle connexion. | Tester une mise à jour concurrente de la vue. ETag et âge sont lus sous deux verrous. Une ligne terminale ne décrit pas toutes les tentatives. |
| [#1000](https://github.com/Thaliph/mock-server/pull/1000) · 1124429 | Job et PodMonitor Gateway, labels personnalisés, rejets de configurations incohérentes. | Recette Operator réelle et cohérence des sélecteurs. Un namespace edge absent de la liste demeure invisible. |

Les 32 tickets de #965 à #996 sont reliés aux 40 constats de la première revue dans Suivi-40.csv. Les liens indiquent une correspondance fonctionnelle. Une issue ouverte, une PR testée et un correctif livré ont des niveaux de preuve distincts.

## 11 · Consommation et performance des proxys

**Observation locale.** Les captures RC1 donnent 17,87 Mio de RSS et 17 descripteurs pour le sidecar, 16,79 Mio et 19 descripteurs pour le contrôleur. Ce sont deux points dans le temps sur un laboratoire de contrôle. Ils ne donnent ni le pic ni le coût marginal sous charge.

| Chemin local · Rust non optimisé | Médiane des p50 | Médiane des p95 | p95 min → max |
|---|---:|---:|---:|
| Serveur seul | 54,5 µs | 337 µs | 279 → 433 µs |
| Proxy sortant | 242 µs | 1 098 µs | 737 → 1 741 µs |
| Proxy avec découverte | 318 µs | 698 µs | 574 → 931 µs |
| Mesh, endpoint local | 526 µs | 2 115 µs | 1 528 → 2 246 µs |

**Protocole.** Code b8b5966. HTTP/1 sur loopback, une connexion persistante par passage, un GET séquentiel, corps « ok ». Quatre rotations, 40 appels d’échauffement et 400 mesurés par chemin et rotation. 7 040 réponses du backend attendu, aucune du backend de repli. La dispersion explique pourquoi le p95 plus bas en discovery ne justifie aucune conclusion de supériorité. Aucun chiffrement, aucune preuve de capacité maximale.

**Surprise sur la capture.** Un relevé immédiat a lu 1 673 échanges enregistrés sur 1 760. Une autre exécution avec deux secondes d’attente en lit 1 760. Hypothèse à vérifier sur la même exécution avec un signal de drainage. Un test doit attendre la fin explicite du traitement ou une échéance diagnostiquée. Un délai fixe n’établit pas une perte.

**Budget du chart.** 50 mCPU et 64 Mio demandés par sidecar, limite de 128 Mio. À 100 pods, 5 cœurs et 6,25 Gio sont demandés. Deux contrôleurs demandent 100 mCPU et 128 Mio ensemble, avec une limite de 768 Mio chacun. La stack Prometheus, Grafana et son auxiliaire ajoute 160 mCPU et 512 Mio demandés. Ces réservations n’incluent ni Valkey ni les applications ni les passerelles.

## 12 · Coût du contrôleur et limites du graphe

**Éviter le polling intégral.** [ui.rs](https://github.com/Thaliph/mock-server/blob/577b68804ed11e6d8630b8a2c6c8346a43514a35/crates/mimic-controller/src/ui.rs#L854-L970) liste les résumés, lit jusqu’à huit rapports simultanés par demande et utilise un sémaphore de deux rendus lourds. Les premiers workloads sont sélectionnés par ordre de nom. Signaler les exclusions et filtrer avant de plafonner. Un serveur peut être sain et une carte incomplète.

| Sources × destinations | Arêtes rendues | Écartées | Construction médiane | Taille SVG |
|---|---:|---:|---:|---:|
| 25 × 4 | 100 | 0 | 0,19 ms | 31 ko |
| 250 × 4 | 1 000 | 0 | 2,10 ms | 303 ko |
| 1 000 × 4 | 2 000 | 2 000 | 11,44 ms | 706 ko |
| 1 000 × 32 | 2 000 | 30 000 | 140,66 ms | 710 ko |
| 1 000 × 64 | 2 000 | 62 000 | 189,78 ms | 716 ko |

**Interprétation.** Le plafond borne l’affichage. La préparation coûte toujours davantage avec les entrées. Le dernier cas omet 96,875 % des arêtes. Les cas synthétiques ont des cibles externes, sans Valkey ni snapshot Kubernetes. Le module de carte est optimisé, les bibliothèques liées proviennent du profil de test. Onze répétitions après échauffement. Comparer les tendances et retester en release.

**HTTP sur RC1.** Carte vide, trois rotations de 200 GET par route via Docker, connexion neuve et plafond 50/s. Sur /v1/map, p95 par passage de 15,7 à 53,4 ms et 0,28 à 0,55 seconde CPU du contrôleur pour 200 lectures. /ui/map renvoie la coque HTML. /v1/map?format=svg calcule le dessin. Ne pas extrapoler à un cluster.

**Cible.** Cache versionné et coalescence par périmètre, invalidation sur changement, temps d’attente du sémaphore, temps Valkey, nombre de résumés ignorés et volume de réponse. Budgéter les lecteurs simultanés et les renouvellements à forte cardinalité. Mesurer un rafraîchissement différentiel face à la lecture complète.

## 13 · Recalibrer les tests avant d’annoncer un SLO

**Gateway.** La suite GW-19 maintient 512 connexions puis tente une connexion supplémentaire. Le premier lancement échoue sur la fermeture attendue sous deux secondes dans le scénario Pipelined. Trois relances du seul GW-19 échouent ensuite à obtenir les 512 connexions bloquées simultanément après le cas Pipelined. Un autre build partageait le quota CPU pendant une partie des essais. Aucune conclusion de dépassement mémoire n’en découle. Le contrôle [server_is_stalled](https://github.com/Thaliph/mock-server/blob/b8b596661c41e31541decedaf2196fd9324dd72f/crates/mimic-sidecar/tests/common/gateway_rig.rs#L343-L353) exige au même instant 512 connexions établies, deux files non vides pour chacune et une file d’écoute vide. Ce critère dépend fortement du noyau, de la machine et de la charge.

**Séparer les assertions.** Publier en test le nombre de connexions acceptées, actives, refusées, la limite effective et les horodatages. Prouver la préparation avec une barrière et des compteurs. Mesurer ensuite la fermeture et la non-admission. Enfin, isoler la mémoire dans un cgroup avec RSS, mémoire anonyme, sockets, pic, OOM et throttling. Préserver la limite et consigner un résultat non concluant si le prérequis n’est pas atteint.

| Campagne | Population et variable | Critère d’acceptation |
|---|---|---|
| Fonctionnelle Rust | HTTP/1, h2, gRPC, opaque, flux longs, mock et bascule en vol | Décisions terminales conservées, aucune confusion entre 503 local et réponse distante. |
| Carte | 25 → 1 000 sources, forte densité, homonymes, IP recyclée, troncature | Conservation des poids, état partiel, filtre avant plafond, budget mémoire mesuré. |
| Charge | 10 s et 15 min, paliers ouverts, refus injectés, cible disparue | Résumé durable, partitions complètes, latences qualifiées, jalons CI. |
| Exploitation | Perte de watch, Valkey retardé, contrôleur indisponible, reprise | Fraîcheur par signal, état inconnu borné, réconciliation et retour arrière. |
| Comparaison #844 | Même matériel, mêmes versions, trafic, TLS, retries, logs et instrumentation | Au moins cinq runs randomisés après chauffe, dispersion, CPU par 1 000 succès et coût total. |

**Décision.** Séparer budget de régression CI et objectifs produit. Établir une base release en conditions répétables avant d’attribuer un seuil au p99. Préparer les profils sans proxy, Mimic none, discovery, mesh, mock, Linkerd et Istio sidecar ou ambient, en explicitant les fonctionnalités réellement comparables.

## 14 · Revue défensive et trajectoire mTLS

Le contrôleur cumule des capacités à forte responsabilité. La priorité est de borner ce qu’un compte autorisé, un changement de configuration erroné ou une interruption de service peuvent affecter. Les constats viennent des contrats documentés et des manifests. Cette revue ne démontre aucune compromission.

| Surface | Exposition à prendre en compte | Contrôle à valider |
|---|---|---|
| Interface et rapports | Le port-forward du contrôleur peut rendre lisibles les rapports de plusieurs namespaces. | Vue restreinte par périmètre, autorisation côté serveur, minimisation et audit de lecture et d’export. |
| Identité du contrôleur | Les lectures de ressources peuvent donner davantage que les seuls champs utilisés. Les clés ont leur propre cycle de vie. | Revue des RBAC rendus par profil, identités distinctes pour fonctions sensibles, rotation et absence de données sensibles dans les sorties. |
| Écriture Gateway | Le contrôleur gère des ressources dans les namespaces autorisés. Des politiques d’admission limitent leur forme. | Vérifier que les policies et bindings requis sont effectifs. Maintenir une liste de namespaces minimale. |
| Admission et charge | Injection fail-open, dépendances réelles possibles et transport en clair des identifiants de test. | Blocage des tests en cas de couverture incertaine, données jetables, isolation réseau et preuve indépendante de sortie. |
| Télémétrie | Corps, chemins, attributs et exports peuvent être sensibles. | Masquer avant stockage, limiter taille et rétention, canaris synthétiques, aucune donnée sensible en label. |
| Administration future | Un bouton de mode peut toucher de nombreux workloads. | Séparer lecteur, opérateur et approbateur. Vérifier version, portée, expiration, traçabilité, propriétaire et rollback. |

**mTLS.** Distinguer HTTPS côté Gateway, TLS applicatif, politique de mesh et session réellement authentifiée. La version de revue ne prouve pas une protection mTLS généralisée entre pods. Exiger confirmation du pair, rotation sans rupture, compatibilité de versions, état inconnu pour les connexions non corrélées et absence de repli non autorisé sous politique stricte. Les exceptions doivent être explicites, bornées et observables.

[Modèle de sécurité documenté](https://github.com/Thaliph/mock-server/blob/577b68804ed11e6d8630b8a2c6c8346a43514a35/docs/wiki/Security.md) · [RBAC rendu par Helm](https://github.com/Thaliph/mock-server/blob/577b68804ed11e6d8630b8a2c6c8346a43514a35/deploy/helm/mimic/templates/rbac.yaml) · [Trajectoire #927](https://github.com/Thaliph/mock-server/issues/927).


## 15 · Plan de livraison et critères de décision

**Prochaine itération.** Publier les reproductions avant de modifier la sémantique du graphe. Faire avancer en parallèle le guide d’installation et les contrôles d’isolement. La partie lecture du contrôleur peut progresser dès que les états inconnus sont visibles. La modification d’une politique attend les contrôles d’accès et de concurrence.

| Lot | Dépendances | Résultat à montrer en revue |
|---|---|---|
| A · Confiance | Correctifs carte, inventaire UID et dernier saut | Démonstration du 100/7 conservé, d’un pod invisible et des deux formes de repli sur vue ancienne. |
| B · Supervision | Cibles par rôle, labels de portée, réglages explicites | Même scénario sur deux clusters sans fusion. Démo et Operator avec résultats vérifiables. |
| C · Isolement | Résumé de tir, témoins réseau, événements corrélés | La bascule d’un pod au milieu du tir arrête la promotion, même avec 100 % de 2xx. |
| D · Expérience | Historique borné, Gateway, quasi temps réel, logs | Un clic explique le 503, la copie, la règle utilisée et l’identité connue ou manquante. |
| E · Plateforme | Budgets release, collecte externe et politiques | Dégradation contrôlée, rotation, mTLS réellement négocié et périmètre des exceptions visible. |

**Lecture du backlog.** Les 26 lots de travail détaillés plus loin regroupent les 40 constats initiaux et les observations de cette passe. Huit P0 bloquent une promesse de sûreté, un verdict ou une livraison. Seize P1 sont nécessaires à une exploitation fiable. Deux P2 requièrent un arbitrage produit. Les priorités et les tailles sont des estimations de revue.

S désigne un changement local borné. M couvre un composant et ses tests. L implique plusieurs composants ou un changement de contrat. XL demande une conception transverse et un déploiement progressif. Les tailles ne représentent pas des jours de travail. Réévaluer après un prototype et une recette en cluster.

**Livrables.** Les dix premières planches illustrent la console Rust. Les dix suivantes montrent Grafana alimenté par des données de test. Chaque écran dispose de son fichier PNG. Le guide de mise en service précise les versions et les limites. Le bref document DEV-HANDOFF.md est rédigé en anglais pour l’équipe du dépôt.


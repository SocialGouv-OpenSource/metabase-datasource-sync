# ADR 0001 — Adoption des sources Metabase migrées

Date : 2026-11-17 · Statut : accepté · Arbitrage : Jo

## Contexte

Les instances Metabase d'Atlas v2 naissent d'un **dump/restore** de l'instance v1
(workflows `migration-pg-restore-replace`). Une source copiée ainsi garde son `id`, son nom, son
moteur, son port et sa `description` — mais son **hôte, son dbname et son utilisateur** sont ceux
de l'ancienne plateforme (prouvé en prod le 2026-11-05 : `réécrite (host,dbname,user)`).

Le réconciliateur retrouve une source par son **nom** puis par son **adressage**
(moteur, host, port, dbname) ; après une migration, ni l'un ni l'autre ne matchent. Avec
`CREATE_IF_MISSING=true`, il créait des sources neuves et vides à côté (SIRENA prod, ids 5 et 6)
tandis que questions et tableaux de bord restaient sur les sources migrées, cassées.

Le correctif 0.3.0 (`DS<i>_ID`) résout le cas à la main : l'opérateur lit l'identifiant dans
l'admin Metabase et le pose dans les values. Avec plusieurs environnements à aligner (SIRENA ×4,
domifa, puis chaque futur produit), ce geste manuel par env par source est le coût à éliminer.

## Options

1. **Le registre de la mairie** — l'identité dans le **KV Vault** (`METABASE_DB_ID` dans
   `databases/<cpgId>`, déjà extrait automatiquement dans le Secret monté par la composition
   Atlas). La vérité vit avec les faits stables de la base ; pas d'MR gitops ; réutilisable par
   tout autre outil du namespace. Coût : convention de clé réservée dans le binaire,
   traçabilité hors gitops, test local plus lourd (pas de Vault en local).
2. **L'ordre de mission** — l'identité dans les **values** (`DS<i>_ID`, livré). Visible,
   versionnée, testable de bout en bout immédiatement. Coût : une MR par env par source au
   premier passage.
3. **Le déménageur traduit** — le **template `data-migration`** repointe les sources via l'API
   Metabase après le restore : il est le seul autre acteur à connaître les deux côtés au moment
   T0. Coût : creds admin Metabase dans le contexte de migration, évolution du template partagé,
   et rien de durable côté Metabase.

Aucune de ces options ne résout le **stock déjà migré** : rien, nulle part, ne lie une source v1
à la base v2 tant que quelqu'un n'écrit pas ce lien. Et aucune ne rend les migrations
**suivantes** gratuites sans un mécanisme additionnel : le **marqueur de possession**.

## Décision

1. **Marqueur de possession dans `description`.** À chaque écriture qu'il fait (création,
   adoption, réécriture), le réconciliateur y fusionne une ligne
   `managed-by=metabase-datasource-sync ds=<identité logique>`. Une source ainsi marquée est
   retrouvée **par son marqueur seul** — avant le nom et l'adressage. Comme un dump/restore
   préserve `description`, toute migration ultérieure se ré-adopte sans geste : la photocopie
   emporte la mention.
2. **L'identité logique est le `secretName`** (l'identifiant Atlas de la paire rôle↔base, stable
   à la rotation) : le chart le pose en `DS<i>_LOGICAL_ID` ; défaut binaire : le nom de l'entrée.
   Les renames dans les values ne cassent donc pas le marqueur.
3. **Le premier passage reste dans les values** (`DS<i>_ID`), accompagné d'une **découverte
   assistée** : à la création, si des sources non marquées du même moteur existent déjà, le
   programme les liste (id, nom) dans son journal — l'opérateur colle l'id, une seule fois.
4. **Le registre Vault est l'extension prévue**, pas l'implémenté : le contrat binaire réserve la
   précédence `DS<i>_ID` (env) > fichier `METABASE_DB_ID` (Secret monté) > rien. L'activer ne
   casse rien et ne se re-teste pas.

## Conséquences

- La brique possède **une ligne** de `description` (la sienne), pas le champ : fusion
  verbatim du reste, jamais d'effacement des annotations humaines ; le `PUT` renvoie toujours
  `description` fusionnée quand l'API la renvoie (absente des vieilles versions → non envoyée,
  pour ne rien effacer).
- `description` **n'entre pas** dans l'empreinte ni dans la dérive : écrire le marqueur ne
  déclenche pas de boucle de réécriture.
- Deux sources marquées pour la même entrée : **refus bruyant**. Une source marquée pour une
  autre entrée (ou pour une entrée disparue) : **jamais candidate**, ni par nom ni par adresse.
  Un `DS<i>_ID` qui vise une source marquée pour une autre entrée : **refus**.
- Les deux charts (le réconciliateur est inliné dans `dnum/metabase`) doivent poser
  `DS<i>_LOGICAL_ID=secretName` : tout changement d'env se fait aux deux endroits.
- Tests : scénario de **re-migration** en acceptation (la source marquée se ré-adopte sans id),
  fusion de `description` vérifiée contre un vrai Metabase ; rouge par mutation avant vert.

## Révision

Activer le registre Vault si un **second consommateur** du même mapping apparaît dans les
namespaces, ou si la friction de l'MR gitops devient démontrée. Réexaminer le marqueur si Metabase
cesse un jour de renvoyer `description` dans la liste (`GET /api/database`) — le garde « champ
absent → non envoyé » fait alors retomber le système sur le comportement 0.3.x sans perte.

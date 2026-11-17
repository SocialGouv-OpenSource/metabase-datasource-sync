# metabase-datasource-sync

Garde les **sources de données d'une instance Metabase** alignées sur des identifiants de base qui
**tournent** — credentials dynamiques Vault, IAM temporaire, rotation planifiée.

```
image : 1,8 Mo, FROM scratch, 0 paquet système
```

## Le problème

Metabase ne lit pas la connexion d'une source de données depuis son environnement : il la garde
**dans sa propre base applicative**, table `metabase_database`, champ `details` — **chiffré** dès
que `MB_ENCRYPTION_SECRET_KEY` est posée.

Quand les identifiants de la base interrogée tournent, cette connexion se périme, et aucun
mécanisme d'exploitation habituel ne la rattrape :

| Piste | Pourquoi elle échoue |
|---|---|
| Variable d'environnement | Metabase ne lit pas ses sources de données depuis l'environnement |
| Redémarrage du pod (Reloader, `kubectl rollout restart`) | même raison : l'information à corriger est en base |
| `UPDATE` SQL sur `details` | il faudrait reproduire le format chiffré de Metabase (AES-CBC-HMAC-SHA512, clé dérivée PBKDF2) — format interne non contractuel, dont la rupture **ne lève aucune erreur** : la source devient simplement illisible |
| Fichier de configuration (`MB_CONFIG_FILE_PATH`) | réservé aux offres **Pro et Enterprise** |

Reste l'API HTTP, seule voie où Metabase reste maître de son propre schéma. C'est ce que fait ce
programme.

## Ce qu'il fait

Un processus unique, qui :

1. lit les identifiants dans un ou plusieurs **Secrets Kubernetes montés en volume** — la seule
   forme qui voie la rotation, une variable d'environnement issue d'un Secret étant **figée au
   démarrage du pod** ;
2. s'authentifie sur Metabase avec un compte **administrateur** (mot de passe **relu dans un
   fichier** à chaque connexion, donc sa propre rotation ne demande pas de redémarrage) ;
3. **crée** la source si elle manque, la **réécrit** si son adressage ou son utilisateur a changé,
   **ne fait rien** sinon.

La boucle est *level-triggered* : elle repasse par l'API toutes les `RECONCILE_SECONDS` même sans
changement local, plutôt que de dépendre d'un front qui, manqué, laisserait une dérive
silencieuse. Un échec transitoire est journalisé et retenté ; un échec **durable** cesse de
rafraîchir un fichier de heartbeat, ce qu'une sonde de liveness transforme en redémarrage visible.

Le throttling de `/api/session` est respecté à la lettre : Metabase refuse toute connexion tant que
le compte cumule 10 échecs dans l'heure, et **chaque refus compte**. Après un refus pour throttling,
le programme ne retente donc pas avant une heure — retenter plus tôt garderait le compte admin
verrouillé indéfiniment, pour lui comme pour les humains qui le partagent.

Aucun mot de passe n'est journalisé, y compris dans les corps d'erreur renvoyés par Metabase.

## Configuration

Tout passe par l'environnement.

| Variable | Défaut | Rôle |
|---|---|---|
| `MB_URL` | — (obligatoire) | URL de l'instance, joignable depuis ce processus |
| `MB_ADMIN_EMAIL` | — (obligatoire) | compte **administrateur** Metabase |
| `MB_ADMIN_PASSWORD_FILE` | — (obligatoire) | **chemin** du fichier portant son mot de passe |
| `POLL_SECONDS` | `30` | période de relecture des Secrets montés |
| `RECONCILE_SECONDS` | `600` | période de vérification complète contre l'API, même sans changement |
| `HTTP_TIMEOUT` | `30` | délai maximum d'un appel |
| `HEARTBEAT_FILE` | `/tmp/alive` | fichier touché à chaque cycle réussi |
| `CREATE_IF_MISSING` | `true` | créer la source si elle n'existe pas (voir l'avertissement) |
| `DS_COUNT` | `0` | nombre de sources |
| `DS<i>_NAME` | — | nom affiché dans Metabase ; sert de clé d'idempotence |
| `DS<i>_ID` | — | identifiant Metabase de la source à adopter ; prime sur le nom et l'adressage, interdit la création (voir « Instance migrée ») |
| `DS<i>_LOGICAL_ID` | nom de l'entrée | identité logique portée dans `description` ; le chart y met le `secretName` (voir « Instance migrée ») |
| `DS<i>_ENGINE` | `postgres` | moteur Metabase |
| `DS<i>_DIR` | — | répertoire où le Secret est monté |
| `DS<i>_KEYS` | `{}` | JSON : champ de `details` → nom du fichier dans `DS<i>_DIR` |
| `DS<i>_EXTRA` | `{}` | JSON : champs de `details` posés tels quels |

Exemple pour une base PostgreSQL dont le Secret porte les clés `PG*` :

```sh
DS_COUNT=1
DS0_NAME='MonProduit'
DS0_DIR=/var/run/secrets/datasources/0
DS0_KEYS='{"host":"PGHOST","port":"PGPORT","dbname":"PGDATABASE","user":"PGUSER","password":"PGPASSWORD","ssl-mode":"PGSSLMODE"}'
DS0_EXTRA='{"ssl":true,"tunnel-enabled":false}'
```

Sur Kubernetes, le déploiement est fourni par un chart Helm `metabase-datasource-sync` qui pose
ces variables, monte les Secrets en volume et câble la sonde de liveness sur le heartbeat.
*(Pour la DNUM : il vit dans le dépôt de charts transverses, dossier
`dnum/metabase-datasource-sync`.)*

> ⚠️ **Les droits d'une source NEUVE sont ceux de Metabase, pas les vôtres.** Créer une source
> donne aux groupes Metabase existants les permissions que Metabase applique par défaut — elles
> peuvent autoriser les requêtes natives et les téléchargements. Chiffrer les identifiants ne
> cloisonne pas les données. Régler les permissions côté Metabase, et vérifier avec un compte
> non-admin. Pour garder ce provisioning manuel : `CREATE_IF_MISSING=false`.

## Instance migrée : la possession, pas le repérage

Une instance Metabase restaurée depuis une autre (dump de l'ancienne plateforme) porte des sources
au nom de l'ancienne instance, pointées sur l'**ancien** hôte. Ni le nom de la configuration ni
l'adressage ne les retrouvent — l'hôte change par définition — et, sans autre consigne, le
programme crée des sources neuves et vides à côté, tandis que questions et tableaux de bord restent
sur les anciennes, cassées.

**Le marqueur** : à chaque écriture qu'il fait (création, adoption, réécriture), le programme
fusionne dans la `description` de la source une ligne
`managed-by=metabase-datasource-sync ds=<identité logique>` — le reste du texte, s'il y en a, est
préservé verbatim. Une source marquée pour une entrée est ensuite retrouvée **par son marqueur
seul**, avant le nom et l'adressage ; comme un dump/restore préserve `description`, toute
migration ultérieure se ré-adopte sans geste. L'identité logique est `DS<i>_LOGICAL_ID` — le
chart y met le `secretName`, stable aux rotations et aux renames.

**Le premier passage** reste manuel : rien ne lie une source v1 à la base v2 tant que personne ne
l'a écrit. `DS<i>_ID` nomme la source à adopter par son identifiant (visible dans l'URL de
l'administration Metabase : `/admin/databases/<id>`) ; à la première réécriture, le marqueur est
posé, et l'environnement ne redemande jamais rien. Quand le programme crée une source alors que
des sources sans marqueur existent déjà, il liste ces candidates avec leur identifiant dans son
journal — c'est le symptôme exact d'une instance migrée non rattachée.

## Ce qu'il refuse de faire

- **Écrire dans une base réservée** de Metabase (`is_sample`, `is_audit`, `is_attached_dwh`).
- **Créer une source épinglée.** Une source dont `DS<i>_ID` est posé et qui n'existe pas est une
  erreur, pas un manque à combler.
- **Toucher une source possédée par une autre entrée.** Une source marquée pour une identité
  logique donnée n'est candidate que pour elle ; ni le nom ni l'adressage d'une autre entrée ne
  peuvent l'adopter, et un `DS<i>_ID` qui la vise est un refus.
- **Choisir entre deux sources marquées pour la même entrée** : deux sources portant le marqueur
  d'une même identité est une situation ambiguë, refusée bruyamment.
- **Choisir entre deux candidates.** Une source est retrouvée par son nom, à défaut par
  `(moteur, host, port, dbname)`. Si plusieurs correspondent, il refuse bruyamment plutôt que de
  réécrire la connexion d'une source qui ne lui appartient pas.
- **Renommer une source existante.** Le nom affiché est celui de l'utilisateur ; les questions
  référencent l'identifiant, pas le nom.
- **Écraser des réglages qu'il ne possède pas.** `is_on_demand`, `cache_ttl`, `schedules` et
  consorts sont relus de l'existant et renvoyés tels quels — un `PUT` partiel les remettrait à
  leur défaut.

## Développement

La chaîne d'outils vient de [devbox](https://www.jetify.com/devbox) et toutes les commandes du
dépôt vivent dans le `Taskfile.yml` — c'est aussi ce que la CI lance, mot pour mot :

```sh
devbox install                 # rustup, task, python3 (versions épinglées)
devbox run -- task             # liste les cibles
devbox run -- task check       # LA porte : msrv, format, clippy, unitaires, acceptation
devbox run -- task test        # boucle courte : unitaires + acceptation
devbox run -- task image       # construit l'image et vérifie qu'elle démarre
```

Avec [direnv](https://direnv.net/) (`devbox generate direnv`), le préfixe `devbox run --` disparaît.

La version de Rust n'est pas choisie par devbox : elle est nommée dans `rust-toolchain.toml`, que
rustup lit sur le poste **et** sur le runner de CI, et l'image de build du `Dockerfile` la suit.
Le compilateur qui construit le binaire publié est donc celui que la CI a éprouvé.

`task msrv` garde les deux moitiés du contrat : que ces trois déclarations et le `rust-version` de
`Cargo.toml` s'accordent, **et** qu'aucune dépendance verrouillée ne réclame plus récent. La
seconde n'est pas donnée par l'épinglage : avec le resolver v2, le `rust-version` d'une dépendance
est indicatif, et un canal 1.85 compile sans broncher un arbre qui déclare 1.88.

`task acceptance:real` attend une instance Metabase et un PostgreSQL joignables ; la CI les fournit
en services. En local :

```sh
docker network create mds-test
docker run -d --name mds-pg --network mds-test -e POSTGRES_PASSWORD=postgres \
  -e POSTGRES_DB=app -p 55432:5432 postgres:16-alpine
docker run -d --name mds-metabase --network mds-test -p 3000:3000 \
  -e MB_ENCRYPTION_SECRET_KEY=une-cle-de-test-suffisamment-longue metabase/metabase:v0.63.15
PG_HOST_FOR_METABASE=mds-pg PG_LOCAL_PORT=55432 devbox run -- task acceptance:real
```

La **suite d'acceptation** décrit un comportement, pas une implémentation : elle pilote le binaire
par son environnement et ses fichiers, et vérifie l'état d'un faux Metabase qui reproduit les
comportements du vrai susceptibles de piéger un client naïf (fusion de `details`, remise à zéro
des champs absents d'un `PUT`, throttling des connexions). Elle peut viser n'importe quelle
implémentation :

```sh
SYNC_CMD=/chemin/vers/une/autre/implementation python3 tests/acceptance.py
```

C'est ainsi qu'a été prouvée la parité de ce binaire avec l'implémentation Python d'origine
(0.1.0) : **les 41 mêmes assertions, le même journal**.

## Publier une version

Une image publiée doit être un commit que la CI a éprouvé. Ça ne va pas de soi ici : `ci.yml` ne
tourne **pas** sur un tag, et une protection posée sur `main` ne protège **pas** les tags — un
`git tag` sur n'importe quel commit suffirait sinon à publier n'importe quoi. Le job `tag-eprouve`
de `docker-release.yaml` refuse donc de publier un tag dont le commit n'est pas sur `main` ou dont
les checks requis ne sont pas verts **sur ce commit précis**.

La version n'est plus bumpée par poussée directe : elle passe par une PR, comme le reste.

1. **La PR de version** — bumper `version` dans `Cargo.toml`, puis régénérer le lock :
   ```sh
   devbox run -- cargo update --workspace --offline   # ou `cargo build --locked` qui échouera et dira quoi faire
   ```
   `Cargo.lock` doit suivre : le `Dockerfile` construit avec `--locked` et refuse un lock en
   retard. Ouvrir la PR, la faire passer.
2. **Attendre la CI de `main`.** Le merge produit un commit neuf dont la CI démarre à cet
   instant ; un tag posé avant qu'elle finisse sera **refusé**, et c'est voulu.
3. **Vérifier avant de taguer** — le même contrôle que la CI, en local :
   ```sh
   devbox run -- task release:check -- $(git rev-parse origin/main)
   ```
4. **Taguer et pousser** :
   ```sh
   git tag v0.2.4 origin/main && git push origin v0.2.4
   ```
   Le tag doit correspondre au `version` de `Cargo.toml` — un autre garde, plus ancien, refuse de
   publier un binaire dont le `--version` mentirait.
5. **Épingler par digest chez le consommateur.** Le workflow imprime le digest publié ; un tag
   reste mutable, un digest non.

//! Une source de données à réconcilier : sa configuration, l'état voulu, et la recherche de son
//! équivalent côté Metabase.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::redact;
use crate::secrets;

/// Champs de `details` visibles dans la réponse de l'API — le password, lui, n'est jamais renvoyé.
/// Ils servent à détecter une dérive DISTANTE ; la dérive LOCALE se détecte par empreinte
/// complète, ce qui couvre une rotation de password sans changement d'utilisateur.
pub const VISIBLE: [&str; 4] = ["host", "port", "dbname", "user"];

/// Réglages appartenant à l'utilisateur, pas à ce programme : ils sont relus de l'existant et
/// renvoyés tels quels dans le PUT. Sans ça, Metabase remet à leur défaut les champs absents du
/// payload (`is_on_demand` → false, `cache_ttl` → nil).
pub const PRESERVED: [&str; 7] = [
    "is_on_demand",
    "is_full_sync",
    "auto_run_queries",
    "cache_ttl",
    "refingerprint",
    "schedules",
    "settings",
];

/// Bases internes de Metabase : les toucher est refusé par l'API, et les confondre avec une cible
/// serait un détournement.
pub const RESERVED: [&str; 3] = ["is_sample", "is_audit", "is_attached_dwh"];

pub struct DataSource {
    pub name: String,
    /// Identifiant Metabase de la source à adopter. Posé, il prime sur le nom et l'adressage, et
    /// interdit toute création : c'est la seule clé qui survive à une migration d'instance, où le
    /// nom vient de l'ancienne instance et l'adresse change par définition.
    pub id: Option<i64>,
    /// Identité logique portée par le marqueur écrit dans `description` (cf. ADR 0001). Le chart
    /// y met le `secretName` — l'identifiant Atlas de la paire rôle↔base, stable à la rotation ;
    /// défaut : le nom de l'entrée.
    pub logical_id: String,
    pub engine: String,
    pub dir: PathBuf,
    pub keys: BTreeMap<String, String>,
    pub extra: Map<String, Value>,
}

impl DataSource {
    /// Construit le bloc `details` depuis le Secret monté.
    pub fn wanted_details(&self) -> Result<Map<String, Value>, String> {
        let files = secrets::read_generation(&self.dir)?;
        let mut details = Map::new();
        for (field, filename) in &self.keys {
            let raw = files.get(filename).ok_or_else(|| {
                format!(
                    "clé {} absente du Secret monté sur {}",
                    filename,
                    self.dir.display()
                )
            })?;
            let value = if field == "port" {
                match raw.parse::<i64>() {
                    Ok(port) => Value::from(port),
                    Err(_) => {
                        return Err(format!("port {raw:?} non numérique (fichier {filename})"))
                    }
                }
            } else {
                Value::from(raw.clone())
            };
            details.insert(field.clone(), value);
        }
        for (field, value) in &self.extra {
            details.insert(field.clone(), value.clone());
        }
        // Tout ce qui ressemble à un secret dans `details` est enregistré pour rédaction, pas
        // seulement le champ `password` : un consommateur peut en poser d'autres.
        for (field, value) in &details {
            if field.contains("password") || field == "pass" || field == "tunnel-pass" {
                if let Some(text) = value.as_str() {
                    redact::remember(text);
                }
            }
        }
        Ok(details)
    }

    /// Trouve LA source à mettre à jour, ou `None`. Échoue si la situation est ambiguë : mieux vaut
    /// refuser bruyamment que réécrire la connexion d'une source qui ne nous appartient pas.
    pub fn find_existing<'a>(
        &self,
        databases: &'a [Value],
        want: &Map<String, Value>,
    ) -> Result<Option<&'a Value>, String> {
        if let Some(id) = self.id {
            return self.find_pinned(databases, id).map(Some);
        }

        let usable: Vec<&Value> = databases.iter().filter(|db| !is_reserved(db)).collect();

        // Possession d'abord : une source marquée pour cette entrée est LA cible, quoi qu'il en
        // soit du nom et de l'adressage — c'est ce qui rend une migration suivante zéro-touch.
        let mine: Vec<&&Value> = usable
            .iter()
            .filter(|db| DataSource::marker_owner(db).as_deref() == Some(self.logical_id.as_str()))
            .collect();
        if mine.len() > 1 {
            return Err(format!(
                "{} sources portent le marqueur de '{}' — refus de choisir",
                mine.len(),
                self.logical_id
            ));
        }
        if let Some(found) = mine.first() {
            let engine = found.get("engine").and_then(Value::as_str).unwrap_or("");
            if engine != self.engine {
                return Err(format!(
                    "la source marquée pour '{}' existe avec le moteur '{}', attendu '{}' — refus \
                     de la réécrire",
                    self.logical_id, engine, self.engine
                ));
            }
            return Ok(Some(found));
        }

        // Marquée pour un autre propriétaire (ou pour une entrée disparue) : jamais candidate,
        // ni par nom ni par adressage — elle appartient à quelqu'un d'autre.
        let free: Vec<&Value> = usable
            .into_iter()
            .filter(|db| DataSource::marker_owner(db).is_none())
            .collect();

        let by_name: Vec<&&Value> = free
            .iter()
            .filter(|db| db.get("name").and_then(Value::as_str) == Some(self.name.as_str()))
            .collect();
        if by_name.len() > 1 {
            return Err(format!(
                "{} sources portent le nom '{}' — refus de choisir",
                by_name.len(),
                self.name
            ));
        }
        if let Some(found) = by_name.first() {
            let engine = found.get("engine").and_then(Value::as_str).unwrap_or("");
            if engine != self.engine {
                return Err(format!(
                    "la source '{}' existe avec le moteur '{}', attendu '{}' — refus de la réécrire",
                    self.name, engine, self.engine
                ));
            }
            return Ok(Some(found));
        }

        // Repli sur l'adressage : rattrape une source créée à la main sous un autre nom. On exige
        // l'adresse COMPLÈTE et le moteur — un même host/dbname sur un autre port est une autre
        // base.
        let candidates: Vec<&&Value> = free
            .iter()
            .filter(|db| {
                db.get("engine").and_then(Value::as_str) == Some(self.engine.as_str())
                    && ["host", "port", "dbname"].iter().all(|field| {
                        let have = db.get("details").and_then(|d| d.get(*field));
                        comparable(have) == comparable(want.get(*field))
                    })
            })
            .collect();
        if candidates.len() > 1 {
            return Err(format!(
                "{} sources pointent déjà {}:{}/{} — refus de choisir",
                candidates.len(),
                comparable(want.get("host")),
                comparable(want.get("port")),
                comparable(want.get("dbname"))
            ));
        }
        Ok(candidates.first().copied().copied())
    }

    /// Une source épinglée par identifiant existe, n'est pas réservée et porte le bon moteur — ou
    /// c'est une erreur. Jamais `None` : l'absence d'une source épinglée ne doit pas déboucher sur
    /// une création, qui produirait précisément le doublon que l'épinglage sert à éviter.
    fn find_pinned<'a>(&self, databases: &'a [Value], id: i64) -> Result<&'a Value, String> {
        let found = databases
            .iter()
            .find(|db| db.get("id").and_then(Value::as_i64) == Some(id))
            .ok_or_else(|| {
                format!(
                    "la source id {id} ('{}') est introuvable dans Metabase — refus de la créer, \
                     l'identifiant est épinglé",
                    self.name
                )
            })?;
        if is_reserved(found) {
            return Err(format!(
                "la source id {id} est une base réservée de Metabase — refus de la réécrire"
            ));
        }
        let engine = found.get("engine").and_then(Value::as_str).unwrap_or("");
        if engine != self.engine {
            return Err(format!(
                "la source id {id} existe avec le moteur '{engine}', attendu '{}' — refus de la \
                 réécrire",
                self.engine
            ));
        }
        if let Some(owner) = DataSource::marker_owner(found) {
            if owner != self.logical_id {
                return Err(format!(
                    "la source id {id} porte le marqueur de '{owner}' — refus de la réécrire"
                ));
            }
        }
        Ok(found)
    }
}

fn is_reserved(db: &Value) -> bool {
    RESERVED
        .iter()
        .any(|flag| db.get(*flag) == Some(&Value::Bool(true)))
}

/// Préfixe de la ligne de possession que ce programme écrit dans `description` d'une source qu'il
/// gère. Un dump/restore de l'instance préserve `description` : c'est ce qui rend une migration
/// suivante zéro-touch (ADR 0001).
const MARKER_PREFIX: &str = "managed-by=metabase-datasource-sync ds=";

impl DataSource {
    /// La ligne de possession à écrire pour cette entrée.
    pub fn marker_line(&self) -> String {
        format!("{MARKER_PREFIX}{}", self.logical_id)
    }

    /// Le propriétaire déclaré d'une source, lu dans sa ligne de possession — `None` si la source
    /// n'en porte pas. Toute ligne à notre préfixe fait foi, quelle que soit la valeur après
    /// `ds=` : c'est notre espace de noms, personne d'autre ne l'écrit.
    pub fn marker_owner(db: &Value) -> Option<String> {
        db.get("description")?
            .as_str()?
            .lines()
            .find_map(|line| line.strip_prefix(MARKER_PREFIX).map(str::to_string))
    }

    /// `description` fusionnée pour cette entrée : notre ligne de possession est remplacée, tout
    /// le reste est préservé verbatim — les annotations des humains ne sont jamais effacées.
    pub fn merged_description(&self, existing: Option<&str>) -> String {
        let mut kept: Vec<String> = Vec::new();
        if let Some(text) = existing {
            kept.extend(
                text.lines()
                    .filter(|line| !line.starts_with(MARKER_PREFIX))
                    .map(str::to_string),
            );
        }
        kept.push(self.marker_line());
        kept.join("\n")
    }
}

/// Rend un champ JSON sous une forme comparable, quel que soit son type d'origine : un port peut
/// revenir en nombre ou en chaîne selon les versions.
pub fn comparable(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => "null".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

/// Empreinte de l'état voulu, secrets compris — c'est elle qui détecte une rotation dont
/// l'utilisateur ne change pas (un password renouvelé en place, par exemple).
pub fn fingerprint(engine: &str, details: &Map<String, Value>) -> String {
    let payload = serde_json::json!({ "engine": engine, "details": details });
    let canonical = serde_json::to_string(&payload).unwrap_or_default();
    let digest = Sha256::digest(canonical.as_bytes());
    format!("{digest:x}")
}

/// Champs de `details` qui ont dérivé côté Metabase, parmi ceux que l'API renvoie.
pub fn remote_drift(have: Option<&Value>, want: &Map<String, Value>) -> Vec<&'static str> {
    VISIBLE
        .iter()
        .filter(|field| {
            let mine = have.and_then(|d| d.get(**field));
            comparable(mine) != comparable(want.get(**field))
        })
        .copied()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn want() -> Map<String, Value> {
        json!({"host": "h", "port": 5432, "dbname": "app", "user": "v-1", "password": "p"})
            .as_object()
            .unwrap()
            .clone()
    }

    fn source() -> DataSource {
        DataSource {
            name: "Cible".into(),
            id: None,
            logical_id: "Cible".into(),
            engine: "postgres".into(),
            dir: PathBuf::from("/nowhere"),
            keys: BTreeMap::new(),
            extra: Map::new(),
        }
    }

    #[test]
    fn empreinte_sensible_au_password_seul() {
        let mut autre = want();
        autre.insert("password".into(), Value::from("p2"));
        assert_ne!(
            fingerprint("postgres", &want()),
            fingerprint("postgres", &autre)
        );
    }

    #[test]
    fn ignore_les_bases_reservees_meme_a_la_bonne_adresse() {
        let dbs = vec![json!({
            "id": 1, "name": "Sample Database", "engine": "postgres", "is_sample": true,
            "details": {"host": "h", "port": 5432, "dbname": "app"}
        })];
        assert!(source().find_existing(&dbs, &want()).unwrap().is_none());
    }

    #[test]
    fn refuse_deux_candidates_a_la_meme_adresse() {
        let db = json!({
            "id": 1, "name": "Copie", "engine": "postgres",
            "details": {"host": "h", "port": 5432, "dbname": "app"}
        });
        let dbs = vec![db.clone(), db];
        let err = source().find_existing(&dbs, &want()).unwrap_err();
        assert!(
            err.contains("refus de choisir"),
            "message inattendu : {err}"
        );
    }

    #[test]
    fn un_port_different_est_une_autre_base() {
        let dbs = vec![json!({
            "id": 1, "name": "Ailleurs", "engine": "postgres",
            "details": {"host": "h", "port": 6543, "dbname": "app"}
        })];
        assert!(source().find_existing(&dbs, &want()).unwrap().is_none());
    }

    #[test]
    fn refuse_de_reecrire_une_source_dun_autre_moteur() {
        let dbs = vec![json!({"id": 1, "name": "Cible", "engine": "mysql", "details": {}})];
        let err = source().find_existing(&dbs, &want()).unwrap_err();
        assert!(
            err.contains("refus de la réécrire"),
            "message inattendu : {err}"
        );
    }

    fn pinned(id: i64) -> DataSource {
        DataSource {
            id: Some(id),
            ..source()
        }
    }

    /// Le cas d'une instance migrée : la source à adopter porte le nom de l'ancienne instance et
    /// vise l'ancien hôte, tandis qu'une source homonyme de la configuration existe ailleurs.
    #[test]
    fn un_id_epingle_prime_sur_le_nom_et_ladressage() {
        let dbs = vec![
            json!({"id": 2, "name": "Ancien nom", "engine": "postgres",
                   "details": {"host": "ancien-hote", "port": 5432, "dbname": "app"}}),
            json!({"id": 5, "name": "Cible", "engine": "postgres",
                   "details": {"host": "h", "port": 5432, "dbname": "app"}}),
        ];
        let found = pinned(2).find_existing(&dbs, &want()).unwrap().unwrap();
        assert_eq!(found.get("id").and_then(Value::as_i64), Some(2));
    }

    #[test]
    fn un_id_epingle_absent_est_une_erreur_jamais_une_creation() {
        // Une homonyme existe : un repli sur le nom l'adopterait en silence, une absence de
        // résultat ferait créer un doublon. Les deux sont des fautes.
        let dbs = vec![json!({"id": 5, "name": "Cible", "engine": "postgres", "details": {}})];
        let err = pinned(2).find_existing(&dbs, &want()).unwrap_err();
        assert!(err.contains("introuvable"), "message inattendu : {err}");
    }

    #[test]
    fn un_id_epingle_sur_une_base_reservee_est_refuse() {
        let dbs = vec![
            json!({"id": 1, "name": "Sample Database", "engine": "postgres",
                              "is_sample": true, "details": {}}),
        ];
        let err = pinned(1).find_existing(&dbs, &want()).unwrap_err();
        assert!(err.contains("réservée"), "message inattendu : {err}");
    }

    #[test]
    fn un_id_epingle_dun_autre_moteur_est_refuse() {
        let dbs = vec![json!({"id": 2, "name": "Cible", "engine": "mysql", "details": {}})];
        let err = pinned(2).find_existing(&dbs, &want()).unwrap_err();
        assert!(
            err.contains("refus de la réécrire"),
            "message inattendu : {err}"
        );
    }

    #[test]
    fn un_marqueur_pour_moi_prime_sur_le_nom_et_ladressage() {
        // Le cas de la migration suivante : la source restaurée garde son ancien nom et son
        // ancien hôte, mais la mention au crayon a survécu à la photocopie.
        let marker = source().marker_line();
        let dbs = vec![
            json!({"id": 2, "name": "Ancien nom", "engine": "postgres",
                   "description": format!("annotation humaine\n{marker}"),
                   "details": {"host": "ancien-hote", "port": 5432, "dbname": "app"}}),
            json!({"id": 5, "name": "Cible", "engine": "postgres",
                   "details": {"host": "h", "port": 5432, "dbname": "app"}}),
        ];
        let found = source().find_existing(&dbs, &want()).unwrap().unwrap();
        assert_eq!(found.get("id").and_then(Value::as_i64), Some(2));
    }

    #[test]
    fn deux_sources_marquees_pour_moi_sont_refusees() {
        let marker = source().marker_line();
        let db = json!({"id": 1, "name": "A", "engine": "postgres", "description": marker,
                        "details": {}});
        let dbs = vec![db.clone(), db];
        let err = source().find_existing(&dbs, &want()).unwrap_err();
        assert!(
            err.contains("refus de choisir"),
            "message inattendu : {err}"
        );
    }

    #[test]
    fn une_source_marquee_pour_autrui_nest_jamais_candidate() {
        let dbs = vec![json!({"id": 2, "name": "Cible", "engine": "postgres",
                   "description": "managed-by=metabase-datasource-sync ds=autre-entree",
                   "details": {"host": "h", "port": 5432, "dbname": "app"}})];
        // Ni par nom :
        assert!(source().find_existing(&dbs, &want()).unwrap().is_none());
    }

    #[test]
    fn un_id_epingle_sur_une_source_marquee_pour_autrui_est_refuse() {
        let dbs = vec![json!({"id": 2, "name": "Cible", "engine": "postgres",
                   "description": "managed-by=metabase-datasource-sync ds=autre-entree",
                   "details": {}})];
        let err = pinned(2).find_existing(&dbs, &want()).unwrap_err();
        assert!(
            err.contains("marqueur de 'autre-entree'"),
            "inattendu : {err}"
        );
    }

    #[test]
    fn la_description_fusionne_preserve_le_texte_humain_et_remplace_notre_ligne() {
        let s = source();
        // Aucune description : juste la ligne de possession.
        assert_eq!(s.merged_description(None), s.marker_line());
        // Du texte humain est conservé verbatim.
        assert_eq!(
            s.merged_description(Some("annotation humaine")),
            "annotation humaine\n".to_owned() + &s.marker_line()
        );
        // Notre ancienne ligne (autre identité) est remplacée, le reste intact.
        let ancienne = "managed-by=metabase-datasource-sync ds=ancien-nom";
        assert_eq!(
            s.merged_description(Some(&format!("ligne 1\n{ancienne}\nligne 2"))),
            "ligne 1\nligne 2\n".to_owned() + &s.marker_line()
        );
        // Une mention d'un AUTRE outil n'est pas touchée.
        assert!(s
            .merged_description(Some("managed-by=autre-outil ds=x"))
            .starts_with("managed-by=autre-outil ds=x\n"));
        // Idempotent.
        let une_fois = s.merged_description(Some("texte"));
        assert_eq!(s.merged_description(Some(&une_fois)), une_fois);
    }

    #[test]
    fn le_possesseur_se_lit_depuis_la_description() {
        let marked = json!({"description": "x\nmanaged-by=metabase-datasource-sync ds=cible"});
        assert_eq!(DataSource::marker_owner(&marked).as_deref(), Some("cible"));
        assert_eq!(
            DataSource::marker_owner(&json!({"description": "texte nu"})),
            None
        );
        assert_eq!(DataSource::marker_owner(&json!({})), None);
    }

    #[test]
    fn un_port_en_chaine_equivaut_a_un_port_numerique() {
        let dbs = vec![json!({
            "id": 1, "name": "Ailleurs", "engine": "postgres",
            "details": {"host": "h", "port": "5432", "dbname": "app"}
        })];
        assert!(source().find_existing(&dbs, &want()).unwrap().is_some());
    }
}

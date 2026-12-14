//! Application configuration and multi-library profile management.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::error::{Result, ZotError};

/// Operating mode for Zotero synchronization and live fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ZoteroMode {
    #[default]
    Cloud,
    Local,
    Offline,
}

impl ZoteroMode {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "cloud" => Ok(Self::Cloud),
            "local" => Ok(Self::Local),
            "offline" => Ok(Self::Offline),
            other => Err(ZotError::Config(format!(
                "invalid ZOTMCP_MODE '{other}'; expected cloud, local, or offline"
            ))),
        }
    }
}

/// Zotero library kind (`group` or `user`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum LibraryType {
    #[default]
    Group,
    User,
}

impl LibraryType {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "group" | "groups" => Ok(Self::Group),
            "user" | "users" => Ok(Self::User),
            other => Err(ZotError::Config(format!(
                "invalid ZOTERO_LIBRARY_TYPE '{other}'; expected group or user"
            ))),
        }
    }

    pub fn api_segment(self) -> &'static str {
        match self {
            Self::Group => "groups",
            Self::User => "users",
        }
    }
}

/// Named configuration for a single Zotero library and its local storage paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryProfile {
    pub name: String,
    pub mode: ZoteroMode,
    pub library_type: LibraryType,
    pub library_id: String,
    pub api_key: Option<String>,
    pub api_base: String,
    pub stream_url: String,
    pub local_url: String,
    pub db_path: PathBuf,
    pub vectors_path: PathBuf,
    pub allow_delete: bool,
    pub sync_writeback_fulltext: bool,
}

impl LibraryProfile {
    /// Returns the canonical library API path prefix (`groups/<id>` or `users/<id>`).
    pub fn library_prefix(&self) -> Result<String> {
        if self.library_id.trim().is_empty() {
            return Err(ZotError::Config(format!(
                "profile '{}' has empty library_id",
                self.name
            )));
        }
        Ok(format!(
            "{}/{}",
            self.library_type.api_segment(),
            self.library_id.trim()
        ))
    }

    /// Returns the WebSocket subscription topic for this library.
    pub fn stream_topic(&self) -> Result<String> {
        Ok(format!("/{}", self.library_prefix()?))
    }
}

/// Partial profile definition accepted inside `ZOTMCP_PROFILES_JSON`.
#[derive(Debug, Clone, Deserialize)]
struct ProfileOverride {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    mode: Option<ZoteroMode>,
    #[serde(default)]
    library_type: Option<LibraryType>,
    #[serde(default)]
    library_id: Option<String>,
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default)]
    api_base: Option<String>,
    #[serde(default)]
    stream_url: Option<String>,
    #[serde(default)]
    local_url: Option<String>,
    #[serde(default)]
    db_path: Option<PathBuf>,
    #[serde(default)]
    vectors_path: Option<PathBuf>,
    #[serde(default)]
    allow_delete: Option<bool>,
    #[serde(default)]
    sync_writeback_fulltext: Option<bool>,
}

impl ProfileOverride {
    fn merge_onto(&self, base: &LibraryProfile, fallback_name: &str) -> LibraryProfile {
        let name = self
            .name
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| fallback_name.to_string());
        LibraryProfile {
            name,
            mode: self.mode.unwrap_or(base.mode),
            library_type: self.library_type.unwrap_or(base.library_type),
            library_id: self
                .library_id
                .clone()
                .unwrap_or_else(|| base.library_id.clone()),
            api_key: self.api_key.clone().or_else(|| base.api_key.clone()),
            api_base: self
                .api_base
                .clone()
                .unwrap_or_else(|| base.api_base.clone()),
            stream_url: self
                .stream_url
                .clone()
                .unwrap_or_else(|| base.stream_url.clone()),
            local_url: self
                .local_url
                .clone()
                .unwrap_or_else(|| base.local_url.clone()),
            db_path: self.db_path.clone().unwrap_or_else(|| base.db_path.clone()),
            vectors_path: self
                .vectors_path
                .clone()
                .unwrap_or_else(|| base.vectors_path.clone()),
            allow_delete: self.allow_delete.unwrap_or(base.allow_delete),
            sync_writeback_fulltext: self
                .sync_writeback_fulltext
                .unwrap_or(base.sync_writeback_fulltext),
        }
    }
}

/// Supported embedding providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum EmbedderProvider {
    Voyage,
    Gemini,
    #[serde(alias = "openai-compatible")]
    OpenAi,
    #[default]
    None,
}

impl EmbedderProvider {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "voyage" => Ok(Self::Voyage),
            "gemini" | "google" => Ok(Self::Gemini),
            "openai" | "openai-compatible" => Ok(Self::OpenAi),
            "none" | "disabled" | "" => Ok(Self::None),
            other => Err(ZotError::Config(format!(
                "invalid EMBEDDER_PROVIDER '{other}'; expected voyage, gemini, openai, or none"
            ))),
        }
    }
}

/// Supported reranker providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum RerankerProvider {
    Voyage,
    #[default]
    None,
}

impl RerankerProvider {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "voyage" => Ok(Self::Voyage),
            "none" | "disabled" | "" => Ok(Self::None),
            other => Err(ZotError::Config(format!(
                "invalid RERANKER_PROVIDER '{other}'; expected voyage or none"
            ))),
        }
    }
}

/// Embedding configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmbedderConfig {
    pub provider: EmbedderProvider,
    pub api_key: Option<String>,
    pub base_url: String,
    pub model: String,
    pub dim: usize,
}

/// Reranker configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RerankerConfig {
    pub provider: RerankerProvider,
    pub api_key: Option<String>,
    pub base_url: String,
    pub model: String,
}

/// External metadata, OCR, and scholarly discovery service URLs and keys.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpstreamConfig {
    pub translation_url: Option<String>,
    pub openalex_api_key: Option<String>,
    pub openalex_base_url: String,
    pub unpaywall_email: Option<String>,
    pub unpaywall_base_url: String,
    pub crossref_base_url: String,
    pub doab_base_url: String,
    pub oapen_base_url: String,
    pub openlibrary_base_url: String,
    pub google_books_base_url: String,
    pub loc_sru_base_url: String,
    pub courtlistener_base_url: String,
    pub courtlistener_api_key: Option<String>,
    pub mistral_api_key: Option<String>,
    pub mistral_base_url: String,
}

/// Complete runtime configuration loaded from environment variables.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppConfig {
    pub default_profile: String,
    pub profiles: BTreeMap<String, LibraryProfile>,
    pub upstream: UpstreamConfig,
    pub embedder: EmbedderConfig,
    pub reranker: RerankerConfig,
    pub require_otlp: bool,
}

impl AppConfig {
    /// Load configuration from process environment variables.
    pub fn from_env() -> Result<Self> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// Load configuration from a deterministic lookup function (for hermetic tests).
    pub fn from_lookup<F>(lookup: F) -> Result<Self>
    where
        F: Fn(&str) -> Option<String>,
    {
        let get = |key: &str| -> Option<String> {
            lookup(key).and_then(|v| {
                let trimmed = v.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                }
            })
        };

        let mode = match get("ZOTMCP_MODE") {
            Some(v) => ZoteroMode::parse(&v)?,
            None => ZoteroMode::Cloud,
        };
        let library_type = match get("ZOTERO_LIBRARY_TYPE") {
            Some(v) => LibraryType::parse(&v)?,
            None => LibraryType::Group,
        };
        let db_path = get("ZOTMCP_DB_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("./data/zotmcp.db"));
        let vectors_path = get("ZOTMCP_VECTORS_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                db_path
                    .parent()
                    .map(|p| p.join("vectors.sq8"))
                    .unwrap_or_else(|| PathBuf::from("./data/vectors.sq8"))
            });

        let allow_delete = match get("ZOTMCP_ALLOW_DELETE") {
            Some(v) => parse_bool(&v, "ZOTMCP_ALLOW_DELETE")?,
            None => false,
        };
        let sync_writeback_fulltext = match get("ZOTMCP_SYNC_WRITEBACK_FULLTEXT") {
            Some(v) => parse_bool(&v, "ZOTMCP_SYNC_WRITEBACK_FULLTEXT")?,
            None => false,
        };

        let base_profile = LibraryProfile {
            name: "default".to_string(),
            mode,
            library_type,
            library_id: get("ZOTERO_LIBRARY_ID").unwrap_or_default(),
            api_key: get("ZOTERO_API_KEY"),
            api_base: get("ZOTERO_API_BASE")
                .unwrap_or_else(|| "https://api.zotero.org".to_string()),
            stream_url: get("ZOTERO_STREAM_URL")
                .unwrap_or_else(|| "wss://stream.zotero.org".to_string()),
            local_url: get("ZOTERO_LOCAL_URL")
                .unwrap_or_else(|| "http://127.0.0.1:23119/api".to_string()),
            db_path,
            vectors_path,
            allow_delete,
            sync_writeback_fulltext,
        };

        let mut profiles = BTreeMap::new();
        profiles.insert("default".to_string(), base_profile.clone());
        let mut default_profile = "default".to_string();

        if let Some(raw_profiles) = get("ZOTMCP_PROFILES_JSON") {
            let parsed: serde_json::Value = serde_json::from_str(&raw_profiles)
                .map_err(|e| ZotError::Config(format!("invalid ZOTMCP_PROFILES_JSON JSON: {e}")))?;
            match parsed {
                serde_json::Value::Object(map) => {
                    let mut first_name: Option<String> = None;
                    for (name, val) in map {
                        if first_name.is_none() {
                            first_name = Some(name.clone());
                        }
                        let over: ProfileOverride = serde_json::from_value(val).map_err(|e| {
                            ZotError::Config(format!(
                                "invalid profile '{name}' in ZOTMCP_PROFILES_JSON: {e}"
                            ))
                        })?;
                        let merged = over.merge_onto(&base_profile, &name);
                        profiles.insert(merged.name.clone(), merged);
                    }
                    if !profiles.contains_key("default") {
                        if let Some(first) = first_name {
                            default_profile = first;
                        }
                    }
                }
                serde_json::Value::Array(items) => {
                    for (idx, val) in items.into_iter().enumerate() {
                        let over: ProfileOverride = serde_json::from_value(val).map_err(|e| {
                            ZotError::Config(format!(
                                "invalid profile at index {idx} in ZOTMCP_PROFILES_JSON: {e}"
                            ))
                        })?;
                        let fallback_name = over.name.clone().ok_or_else(|| {
                            ZotError::Config(format!(
                                "array entry {idx} in ZOTMCP_PROFILES_JSON must set 'name'"
                            ))
                        })?;
                        let merged = over.merge_onto(&base_profile, &fallback_name);
                        profiles.insert(merged.name.clone(), merged);
                    }
                }
                _ => {
                    return Err(ZotError::Config(
                        "ZOTMCP_PROFILES_JSON must be a JSON object or array".to_string(),
                    ));
                }
            }
        }

        let embedder_provider = match get("EMBEDDER_PROVIDER") {
            Some(v) => EmbedderProvider::parse(&v)?,
            None => {
                if get("EMBEDDER_API_KEY").is_some() {
                    EmbedderProvider::Voyage
                } else {
                    EmbedderProvider::None
                }
            }
        };
        let embedder_default_base = match embedder_provider {
            EmbedderProvider::Voyage => "https://api.voyageai.com/v1",
            EmbedderProvider::Gemini => "https://generativelanguage.googleapis.com/v1beta",
            EmbedderProvider::OpenAi => "https://api.openai.com/v1",
            EmbedderProvider::None => "",
        };
        let embedder_default_model = match embedder_provider {
            EmbedderProvider::Voyage => "voyage-context-4",
            EmbedderProvider::Gemini => "gemini-embedding-2",
            EmbedderProvider::OpenAi => "text-embedding-3-small",
            EmbedderProvider::None => "",
        };
        let embedder_default_dim = match embedder_provider {
            EmbedderProvider::Gemini => 3072,
            EmbedderProvider::OpenAi => 1536,
            _ => 1024,
        };
        let embedder_dim = match get("EMBEDDER_DIM") {
            Some(v) => v
                .parse::<usize>()
                .map_err(|e| ZotError::Config(format!("invalid EMBEDDER_DIM '{v}': {e}")))?,
            None => embedder_default_dim,
        };
        if embedder_dim == 0 {
            return Err(ZotError::Config("EMBEDDER_DIM must be > 0".to_string()));
        }

        let reranker_provider = match get("RERANKER_PROVIDER") {
            Some(v) => RerankerProvider::parse(&v)?,
            None => {
                if get("RERANKER_API_KEY").is_some() {
                    RerankerProvider::Voyage
                } else {
                    RerankerProvider::None
                }
            }
        };

        let require_otlp = match get("ZOTMCP_REQUIRE_OTLP") {
            Some(v) => parse_bool(&v, "ZOTMCP_REQUIRE_OTLP")?,
            None => false,
        };

        let upstream = UpstreamConfig {
            translation_url: get("ZOTMCP_TRANSLATION_URL"),
            openalex_api_key: get("OPENALEX_API_KEY"),
            openalex_base_url: get("OPENALEX_BASE_URL")
                .unwrap_or_else(|| "https://api.openalex.org".to_string()),
            unpaywall_email: get("UNPAYWALL_EMAIL"),
            unpaywall_base_url: get("UNPAYWALL_BASE_URL")
                .unwrap_or_else(|| "https://api.unpaywall.org/v2".to_string()),
            crossref_base_url: get("CROSSREF_BASE_URL")
                .unwrap_or_else(|| "https://api.crossref.org".to_string()),
            doab_base_url: get("DOAB_BASE_URL")
                .unwrap_or_else(|| "https://directory.doabooks.org".to_string()),
            oapen_base_url: get("OAPEN_BASE_URL")
                .unwrap_or_else(|| "https://library.oapen.org".to_string()),
            openlibrary_base_url: get("OPENLIBRARY_BASE_URL")
                .unwrap_or_else(|| "https://openlibrary.org".to_string()),
            google_books_base_url: get("GOOGLE_BOOKS_BASE_URL")
                .unwrap_or_else(|| "https://www.googleapis.com/books/v1".to_string()),
            loc_sru_base_url: get("LOC_SRU_BASE_URL")
                .unwrap_or_else(|| "https://lx2.loc.gov/sru/lcdb".to_string()),
            courtlistener_base_url: get("COURTLISTENER_BASE_URL")
                .unwrap_or_else(|| "https://www.courtlistener.com/api/rest/v4".to_string()),
            courtlistener_api_key: get("COURTLISTENER_API_KEY"),
            mistral_api_key: get("MISTRAL_API_KEY"),
            mistral_base_url: get("MISTRAL_BASE_URL")
                .unwrap_or_else(|| "https://api.mistral.ai/v1".to_string()),
        };

        let embedder = EmbedderConfig {
            provider: embedder_provider,
            api_key: get("EMBEDDER_API_KEY"),
            base_url: get("EMBEDDER_BASE_URL").unwrap_or_else(|| embedder_default_base.to_string()),
            model: get("EMBEDDER_MODEL").unwrap_or_else(|| embedder_default_model.to_string()),
            dim: embedder_dim,
        };

        let reranker = RerankerConfig {
            provider: reranker_provider,
            api_key: get("RERANKER_API_KEY"),
            base_url: get("RERANKER_BASE_URL")
                .unwrap_or_else(|| "https://api.voyageai.com/v1".to_string()),
            model: get("RERANKER_MODEL").unwrap_or_else(|| "rerank-3-lite".to_string()),
        };

        Ok(Self {
            default_profile,
            profiles,
            upstream,
            embedder,
            reranker,
            require_otlp,
        })
    }

    /// Resolve a profile by name, or fall back to `default_profile`.
    pub fn profile(&self, name: Option<&str>) -> Result<&LibraryProfile> {
        let key = name.unwrap_or(&self.default_profile);
        self.profiles
            .get(key)
            .ok_or_else(|| ZotError::Config(format!("unknown library profile '{key}'")))
    }
}

fn parse_bool(raw: &str, name: &str) -> Result<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        other => Err(ZotError::Config(format!(
            "invalid boolean value '{other}' for {name}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn parses_profiles_json_and_defaults() {
        let mut env = HashMap::new();
        env.insert("ZOTMCP_MODE".to_string(), "local".to_string());
        env.insert("ZOTERO_LIBRARY_ID".to_string(), "999".to_string());
        env.insert("ZOTERO_LIBRARY_TYPE".to_string(), "user".to_string());
        env.insert("ZOTMCP_DB_PATH".to_string(), "/tmp/main.db".to_string());
        env.insert(
            "ZOTMCP_PROFILES_JSON".to_string(),
            r#"{"research":{"library_type":"group","library_id":"12345","mode":"cloud","allow_delete":true}}"#.to_string(),
        );
        env.insert("EMBEDDER_PROVIDER".to_string(), "gemini".to_string());
        env.insert("EMBEDDER_DIM".to_string(), "1536".to_string());
        env.insert("ZOTMCP_REQUIRE_OTLP".to_string(), "true".to_string());

        let cfg = AppConfig::from_lookup(|k| env.get(k).cloned()).expect("config");
        let def = cfg.profile(None).expect("default profile");
        assert_eq!(def.mode, ZoteroMode::Local);
        assert_eq!(def.library_type, LibraryType::User);
        assert_eq!(def.library_id, "999");
        assert!(!def.allow_delete);
        assert!(!def.sync_writeback_fulltext);
        assert_eq!(def.vectors_path, PathBuf::from("/tmp/vectors.sq8"));

        let res = cfg.profile(Some("research")).expect("research profile");
        assert_eq!(res.mode, ZoteroMode::Cloud);
        assert_eq!(res.library_type, LibraryType::Group);
        assert_eq!(res.library_id, "12345");
        assert!(res.allow_delete);
        assert!(!res.sync_writeback_fulltext);
        assert_eq!(cfg.embedder.provider, EmbedderProvider::Gemini);
        assert_eq!(cfg.embedder.dim, 1536);
        assert!(cfg.require_otlp);
    }

    #[test]
    fn sync_writeback_fulltext_defaults_false_and_supports_overrides() {
        let empty = HashMap::<String, String>::new();
        let cfg_default = AppConfig::from_lookup(|k| empty.get(k).cloned()).unwrap();
        assert!(!cfg_default.profile(None).unwrap().sync_writeback_fulltext);

        let mut env_true = HashMap::new();
        env_true.insert(
            "ZOTMCP_SYNC_WRITEBACK_FULLTEXT".to_string(),
            "true".to_string(),
        );
        env_true.insert(
            "ZOTMCP_PROFILES_JSON".to_string(),
            r#"{"ro":{"library_id":"10","sync_writeback_fulltext":false},"inherit":{"library_id":"11"}}"#
                .to_string(),
        );
        let cfg_true = AppConfig::from_lookup(|k| env_true.get(k).cloned()).unwrap();
        assert!(cfg_true.profile(None).unwrap().sync_writeback_fulltext);
        assert!(
            !cfg_true
                .profile(Some("ro"))
                .unwrap()
                .sync_writeback_fulltext
        );
        assert!(
            cfg_true
                .profile(Some("inherit"))
                .unwrap()
                .sync_writeback_fulltext
        );

        let mut env_false = HashMap::new();
        env_false.insert(
            "ZOTMCP_SYNC_WRITEBACK_FULLTEXT".to_string(),
            "false".to_string(),
        );
        env_false.insert(
            "ZOTMCP_PROFILES_JSON".to_string(),
            r#"{"rw":{"library_id":"12","sync_writeback_fulltext":true}}"#.to_string(),
        );
        let cfg_false = AppConfig::from_lookup(|k| env_false.get(k).cloned()).unwrap();
        assert!(!cfg_false.profile(None).unwrap().sync_writeback_fulltext);
        assert!(
            cfg_false
                .profile(Some("rw"))
                .unwrap()
                .sync_writeback_fulltext
        );

        let mut env_bad = HashMap::new();
        env_bad.insert(
            "ZOTMCP_SYNC_WRITEBACK_FULLTEXT".to_string(),
            "maybe".to_string(),
        );
        assert!(AppConfig::from_lookup(|k| env_bad.get(k).cloned()).is_err());
    }

    #[test]
    fn rejects_invalid_env_values() {
        let mut env = HashMap::new();
        env.insert("ZOTMCP_MODE".to_string(), "bogus".to_string());
        assert!(AppConfig::from_lookup(|k| env.get(k).cloned()).is_err());
    }
}

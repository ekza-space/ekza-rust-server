use std::collections::BTreeMap;
use std::env;
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use solana_pubkey::Pubkey;
use thiserror::Error;

#[derive(Clone, Debug)]
pub struct Config {
    pub host: String,
    /// When present this process serves only the pinned, read-only guest rooms.
    pub guest_rooms: Option<BTreeMap<u32, u64>>,
    /// Trusted Registry origin; empty disables account/catalogue integration.
    pub ekza_registry_url: String,
    pub port: u16,
    pub log_level: String,
    /// Browser Origin allowlist. Applied to REST (CORS) and to the Socket.IO
    /// handshake (requests carrying a non-matching `Origin` are refused).
    pub cors_allowed_origins: Vec<String>,
    pub static_dir: String,
    /// Directory for persisted room state (one JSON file per room).
    pub data_dir: String,
    /// Solana JSON-RPC endpoint used to resolve space ownership.
    pub solana_rpc_url: String,
    /// `solana_ekza_space` program id.
    pub space_program_id: Pubkey,
    /// How long a resolved holder/editor set is trusted before re-querying the chain.
    pub ownership_cache_secs: u64,
    /// Optional comma-separated list of wallets allowed to edit ANY room
    /// (ops / moderation). Empty by default.
    pub moderators: Vec<Pubkey>,
}

impl Config {
    pub fn from_env() -> Result<Self, ConfigError> {
        let host = env::var("HOST").unwrap_or_else(|_| "0.0.0.0".to_string());
        if host.trim().is_empty() {
            return Err(ConfigError::EmptyHost);
        }

        let port_raw = env::var("PORT").unwrap_or_else(|_| "3001".to_string());
        let port = port_raw
            .parse::<u16>()
            .map_err(|_| ConfigError::InvalidPort(port_raw.clone()))?;
        if port == 0 {
            return Err(ConfigError::InvalidPort(port_raw));
        }

        let log_level = env::var("LOG_LEVEL").unwrap_or_else(|_| "info".to_string());
        // No wildcard default: an unset allowlist means "browsers from nowhere".
        let cors_allowed_origins = parse_origins(
            &env::var("CORS_ALLOWED_ORIGINS")
                .unwrap_or_else(|_| "https://space.ekza.io".to_string()),
        )?;
        let static_dir = env::var("STATIC_DIR").unwrap_or_else(|_| "build".to_string());
        let data_dir = env::var("DATA_DIR").unwrap_or_else(|_| "data".to_string());

        let solana_rpc_url = env::var("SOLANA_RPC_URL")
            .unwrap_or_else(|_| "https://api.devnet.solana.com".to_string());
        let space_program_id_raw = env::var("SPACE_PROGRAM_ID")
            .unwrap_or_else(|_| "2WtuXG6AX3erRp6eK5WiSTEEBec5zprQ7qLyLENfMQEH".to_string());
        let space_program_id = Pubkey::from_str(space_program_id_raw.trim())
            .map_err(|_| ConfigError::InvalidPubkey("SPACE_PROGRAM_ID", space_program_id_raw))?;

        let ownership_cache_secs = env::var("OWNERSHIP_CACHE_SECS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(30);

        let moderators = env::var("MODERATOR_WALLETS")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                Pubkey::from_str(s)
                    .map_err(|_| ConfigError::InvalidPubkey("MODERATOR_WALLETS", s.to_string()))
            })
            .collect::<Result<Vec<_>, _>>()?;

        let ekza_registry_url = env::var("EKZA_REGISTRY_URL")
            .unwrap_or_default()
            .trim_end_matches('/')
            .to_string();
        if !ekza_registry_url.is_empty() {
            let url = reqwest::Url::parse(&ekza_registry_url)
                .map_err(|_| ConfigError::InvalidRegistry)?;
            if !url.username().is_empty()
                || url.password().is_some()
                || url.query().is_some()
                || url.fragment().is_some()
                || !(url.scheme() == "https"
                    || (url.scheme() == "http"
                        && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))))
            {
                return Err(ConfigError::InvalidRegistry);
            }
        }
        let guest_rooms = match env::var("EKZA_GUEST_ROOMS") {
            Ok(raw) => Some(parse_guest_rooms(&raw)?),
            Err(env::VarError::NotPresent) => None,
            Err(_) => return Err(ConfigError::InvalidGuestRooms),
        };
        Ok(Self {
            guest_rooms,
            ekza_registry_url,
            host,
            port,
            log_level,
            cors_allowed_origins,
            static_dir,
            data_dir,
            solana_rpc_url,
            space_program_id,
            ownership_cache_secs,
            moderators,
        })
    }

    /// Run before opening any database or exposing a static file service.
    pub fn validate_storage(&self) -> io::Result<()> {
        check_separate_roots(Path::new(&self.static_dir), Path::new(&self.data_dir))
    }

    pub fn socket_path(&self) -> &'static str {
        if self.guest_rooms.is_some() {
            "/guest/socket.io"
        } else {
            "/socket.io"
        }
    }

    pub fn bind_addr(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    pub fn cors_allow_any(&self) -> bool {
        self.cors_allowed_origins.iter().any(|origin| origin == "*")
    }

    pub fn origin_allowed(&self, origin: &str) -> bool {
        self.cors_allow_any()
            || self
                .cors_allowed_origins
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(origin.trim_end_matches('/')))
    }
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("HOST must not be empty")]
    EmptyHost,
    #[error("EKZA_GUEST_ROOMS must list unique room@revision pairs including room 1")]
    InvalidGuestRooms,
    #[error(
        "EKZA_REGISTRY_URL must be HTTPS or loopback HTTP, without credentials/query/fragment"
    )]
    InvalidRegistry,
    #[error("invalid PORT value: {0}")]
    InvalidPort(String),
    #[error("CORS_ALLOWED_ORIGINS must not be empty")]
    EmptyCorsOrigins,
    #[error("invalid pubkey in {0}: {1}")]
    InvalidPubkey(&'static str, String),
}

// Resolve existing ancestors, including symlinks, without creating an empty
// public build for API-only servers. Do not treat dangling links as missing.
fn resolve_root(path: &Path) -> io::Result<PathBuf> {
    if path.as_os_str().is_empty() {
        return Err(io::Error::other("directory path must not be empty"));
    }
    let absolute = env::current_dir()?.join(path);
    let mut existing = absolute.as_path();
    let mut tail = Vec::new();
    loop {
        match existing.canonicalize() {
            Ok(mut root) => {
                if !root.is_dir() {
                    return Err(io::Error::other("expected a directory"));
                }
                root.extend(tail.into_iter().rev());
                return Ok(root);
            }
            Err(err)
                if err.kind() == io::ErrorKind::NotFound
                    && existing
                        .symlink_metadata()
                        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound) =>
            {
                let (Some(name), Some(parent)) = (existing.file_name(), existing.parent()) else {
                    return Err(err);
                };
                tail.push(name);
                existing = parent;
            }
            Err(err) => return Err(err),
        }
    }
}

fn check_separate_roots(public: &Path, private: &Path) -> io::Result<()> {
    let public = resolve_root(public)?;
    let private = resolve_root(private)?;
    if private.starts_with(&public) || public.starts_with(&private) {
        return Err(io::Error::other(
            "STATIC_DIR and DATA_DIR must be separate, non-nested directories",
        ));
    }
    Ok(())
}

fn parse_origins(raw: &str) -> Result<Vec<String>, ConfigError> {
    let origins: Vec<String> = raw
        .split(',')
        .map(|value| value.trim().trim_end_matches('/'))
        .filter(|value| !value.is_empty())
        .map(|value| value.to_string())
        .collect();

    if origins.is_empty() {
        return Err(ConfigError::EmptyCorsOrigins);
    }

    Ok(origins)
}

// Match the canonical decimal IDs and safe integer range used in Core.
// An invalid setting must abort startup instead of enabling the full service.
fn parse_guest_rooms(raw: &str) -> Result<BTreeMap<u32, u64>, ConfigError> {
    let mut rooms = BTreeMap::new();
    for entry in raw.split(',') {
        let (key, value) = entry
            .trim()
            .split_once('@')
            .ok_or(ConfigError::InvalidGuestRooms)?;
        let id = key
            .parse::<u32>()
            .map_err(|_| ConfigError::InvalidGuestRooms)?;
        let revision = value
            .parse::<u64>()
            .map_err(|_| ConfigError::InvalidGuestRooms)?;
        if !(1..=9_999_999).contains(&id)
            || id.to_string() != key
            || revision.to_string() != value
            || revision > 9_007_199_254_740_991
            || rooms.insert(id, revision).is_some()
        {
            return Err(ConfigError::InvalidGuestRooms);
        }
    }
    if !rooms.contains_key(&1) {
        return Err(ConfigError::InvalidGuestRooms);
    }
    Ok(rooms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_and_private_roots_must_be_disjoint_even_before_first_launch() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let data = root.join("data");
        let build = root.join("build");
        check_separate_roots(&build, &data).unwrap();
        assert!(!build.exists());
        assert!(check_separate_roots(root, &data).is_err());
        assert!(check_separate_roots(&data, &data).is_err());
        assert!(check_separate_roots(&data.join("web"), &data).is_err());
        assert!(check_separate_roots(&build, &build.join("private/data")).is_err());
        std::fs::create_dir(&build).unwrap();
        assert!(check_separate_roots(&build.join(".."), &data).is_err());
        check_separate_roots(&build, &root.join("build-private")).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn directory_aliases_cannot_hide_overlap() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let public = root.join("public");
        std::fs::create_dir(&public).unwrap();
        symlink(&public, root.join("alias")).unwrap();
        assert!(check_separate_roots(&public, &root.join("alias/private")).is_err());
        assert!(check_separate_roots(&root.join("alias"), &public.join("private")).is_err());
        symlink(root.join("missing"), root.join("dangling")).unwrap();
        assert!(check_separate_roots(&root.join("dangling"), &root.join("data")).is_err());
    }

    #[test]
    fn guest_rooms_require_an_unambiguous_home_and_pinned_revisions() {
        let rooms = parse_guest_rooms("1@0, 2@7,9999999@9007199254740991").unwrap();
        assert_eq!(rooms.get(&1), Some(&0));
        assert_eq!(rooms.get(&2), Some(&7));
        for raw in [
            "",
            "2@0",
            "0@1,1@2",
            "01@0",
            "1@00",
            "1@0,",
            "1@*",
            "1@-1",
            "1@+1",
            "1@2,1@3",
            "1@9007199254740992",
            "1@0,10000000@1",
        ] {
            assert!(parse_guest_rooms(raw).is_err(), "{raw}");
        }
    }
}

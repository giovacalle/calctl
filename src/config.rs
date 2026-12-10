use std::env;
use std::fs;
use std::io;
use std::path::PathBuf;

use serde::Deserialize;

use crate::protocol::ErrorBody;

#[derive(Debug, Default, Deserialize)]
pub struct Config {
    pub host: Option<String>,
    pub writes: Option<bool>,
}

pub fn config_path() -> Option<PathBuf> {
    if let Some(xdg) = env::var_os("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return Some(PathBuf::from(xdg).join("calctl/config.toml"));
    }

    let home = env::var_os("HOME").filter(|h| !h.is_empty())?;
    Some(PathBuf::from(home).join(".config/calctl/config.toml"))
}

pub fn load() -> Result<Config, ErrorBody> {
    let Some(path) = config_path() else {
        return Ok(Config::default());
    };

    let content = match fs::read_to_string(&path) {
        Ok(content) => content,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Config::default()),
        Err(err) => {
            return Err(ErrorBody::new(
                "invalid_input",
                format!("failed to read config {}: {err}", path.display()),
            ));
        }
    };

    toml::from_str(&content).map_err(|err| {
        ErrorBody::new(
            "invalid_input",
            format!("failed to parse config {}: {err}", path.display()),
        )
    })
}

pub fn resolve_host() -> Result<Option<String>, ErrorBody> {
    if let Some(raw) = env::var_os("CALCTL_HOST")
        && !raw.is_empty()
    {
        let host = raw
            .into_string()
            .map_err(|_| ErrorBody::new("invalid_input", "CALCTL_HOST must be valid UTF-8"))?;
        return Ok(Some(host));
    }

    let cfg = load()?;
    Ok(cfg.host.filter(|h| !h.is_empty()))
}

pub fn writes_enabled() -> Result<bool, ErrorBody> {
    let cfg = load()?;
    Ok(cfg.writes.unwrap_or(true))
}

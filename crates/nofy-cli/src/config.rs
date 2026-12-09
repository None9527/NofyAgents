use clap::ArgMatches;
use nofy_agent_client::{Engine, Error, KernelClient, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use zeroize::Zeroizing;

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(default)]
    profiles: BTreeMap<String, Profile>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    #[serde(skip_serializing_if = "Option::is_none")]
    endpoint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    token_env: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    token_file: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    format: Option<String>,
}

pub struct Settings {
    pub engine: Engine,
    pub format: String,
    pub timeout: Duration,
    pub profile_name: String,
    pub endpoint: String,
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|s| !s.is_empty())
}

fn get(m: &ArgMatches, name: &str) -> Option<String> {
    m.try_get_one::<String>(name).ok().flatten().cloned()
}

pub fn private_text(path: &Path) -> Result<Zeroizing<String>> {
    let before = path.symlink_metadata()?;
    if !before.is_file() || before.file_type().is_symlink() {
        return Err(Error::new(
            "local_input",
            "secret input must be a regular private file",
        ));
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    let mut file = nofy_fs::path::open_no_follow_nonblocking(&options, path)?;
    if !file.metadata()?.is_file() {
        return Err(Error::new(
            "local_input",
            "secret input must be a regular file",
        ));
    }
    nofy_fs::private::verify_private_open_file(&file, path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::PermissionDenied {
            Error::new(
                "local_input",
                "secret input file must be private to the current user",
            )
        } else {
            Error::from(error)
        }
    })?;
    let mut text = Zeroizing::new(String::new());
    file.read_to_string(&mut text)?;
    if text.ends_with('\n') {
        text.pop();
        if text.ends_with('\r') {
            text.pop();
        }
    }
    Ok(text)
}

fn default_config_path_with(
    is_windows: bool,
    mut lookup: impl FnMut(&str) -> Option<String>,
) -> Option<PathBuf> {
    let mut non_empty = |key: &str| lookup(key).filter(|s| !s.is_empty());
    if let Some(xdg) = non_empty("XDG_CONFIG_HOME") {
        return Some(PathBuf::from(xdg).join("nofy").join("config.toml"));
    }
    if is_windows {
        if let Some(appdata) = non_empty("APPDATA") {
            return Some(PathBuf::from(appdata).join("nofy").join("config.toml"));
        }
        if let Some(profile) = non_empty("USERPROFILE") {
            return Some(
                PathBuf::from(profile)
                    .join(".config")
                    .join("nofy")
                    .join("config.toml"),
            );
        }
    }
    non_empty("HOME").map(|p| {
        PathBuf::from(p)
            .join(".config")
            .join("nofy")
            .join("config.toml")
    })
}

pub fn resolve_config_path(m: &ArgMatches) -> Result<PathBuf> {
    get(m, "config")
        .map(PathBuf::from)
        .or_else(|| env("NOFY_CONFIG").map(PathBuf::from))
        .or_else(|| default_config_path_with(cfg!(windows), env))
        .ok_or_else(|| {
            Error::new(
                "local_input",
                "cannot resolve config path; set --config or HOME/XDG_CONFIG_HOME",
            )
        })
}

pub fn profile_name(m: &ArgMatches) -> String {
    get(m, "profile")
        .or_else(|| env("NOFY_PROFILE"))
        .unwrap_or_else(|| "local".into())
}

fn write_atomic_private(path: &Path, content: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| Error::new("local_io", "config parent directory missing"))?;
    let _guard = nofy_fs::private::ensure_private_dir(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    nofy_fs::private::set_file_mode(temp.as_file(), 0o600)?;
    temp.as_file_mut().write_all(content)?;
    temp.as_file_mut().flush()?;
    temp.as_file().sync_all()?;
    nofy_fs::durable::persist_file(temp, path)?;
    nofy_fs::durable::sync_directory(parent)?;
    Ok(())
}

fn managed_token_path(config_path: &Path, profile: &str) -> Result<PathBuf> {
    if profile.is_empty()
        || !profile
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        || matches!(profile, "." | "..")
    {
        return Err(Error::new(
            "local_input",
            "profile name must contain only ASCII letters, digits, '.', '-' or '_'",
        ));
    }
    let dir = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    Ok(dir.join("tokens").join(format!("{profile}.token")))
}

/// Save login profile settings (endpoint + token reference or private stdin token file).
pub fn save_login(
    m: &ArgMatches,
    endpoint: &str,
    stdin_token: Option<Zeroizing<String>>,
) -> Result<(PathBuf, String, Option<PathBuf>)> {
    let config_path = resolve_config_path(m)?;
    let name = profile_name(m);
    let mut config = if config_path.exists() {
        toml::from_str::<Config>(&std::fs::read_to_string(&config_path)?)
            .map_err(|_| Error::new("local_input", "invalid client TOML configuration"))?
    } else {
        Config::default()
    };

    let explicit_env = get(m, "token_env");
    let explicit_file = get(m, "token_file").map(PathBuf::from);
    if usize::from(stdin_token.is_some())
        + usize::from(explicit_env.is_some())
        + usize::from(explicit_file.is_some())
        > 1
    {
        return Err(Error::new(
            "local_input",
            "choose at most one of --token-stdin, --token-env, or --token-file",
        ));
    }

    let mut stored_token_file = None;
    let (token_env, token_file) = if let Some(secret) = stdin_token {
        if secret.is_empty() || secret.chars().any(char::is_whitespace) {
            return Err(Error::new("local_input", "invalid kernel access token"));
        }
        if let Some(config_dir) = config_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            let _guard = nofy_fs::private::ensure_private_dir(config_dir)?;
        }
        let target = managed_token_path(&config_path, &name)?;
        write_atomic_private(&target, secret.as_bytes())?;
        stored_token_file = Some(target.clone());
        (None, Some(target))
    } else if let Some(path) = explicit_file {
        let _ = private_text(&path)?;
        (None, Some(path))
    } else {
        (explicit_env, None)
    };

    let format = get(m, "format");
    if let Some(fmt) = &format
        && !matches!(fmt.as_str(), "json" | "text")
    {
        return Err(Error::new("local_input", "format must be json or text"));
    }

    config.profiles.insert(
        name.clone(),
        Profile {
            endpoint: Some(endpoint.to_owned()),
            token_env,
            token_file,
            format,
        },
    );
    let rendered = toml::to_string_pretty(&config)
        .map_err(|_| Error::new("local_io", "failed to serialize client TOML configuration"))?;
    write_atomic_private(&config_path, rendered.as_bytes())?;
    Ok((config_path, name, stored_token_file))
}

/// Remove a stored profile from the config file (and its managed token file if present).
pub fn remove_login(m: &ArgMatches) -> Result<(PathBuf, String, bool)> {
    let config_path = resolve_config_path(m)?;
    let name = profile_name(m);
    let managed = managed_token_path(&config_path, &name)?;
    let mut removed = false;

    if config_path.exists() {
        let mut config = toml::from_str::<Config>(&std::fs::read_to_string(&config_path)?)
            .map_err(|_| Error::new("local_input", "invalid client TOML configuration"))?;
        if config.profiles.remove(&name).is_some() {
            removed = true;
            let rendered = toml::to_string_pretty(&config).map_err(|_| {
                Error::new("local_io", "failed to serialize client TOML configuration")
            })?;
            write_atomic_private(&config_path, rendered.as_bytes())?;
        }
    }
    if managed.is_file() {
        let _ = std::fs::remove_file(&managed);
        removed = true;
    }
    Ok((config_path, name, removed))
}

pub fn load(m: &ArgMatches, http_mcp: bool) -> Result<Settings> {
    let default_path = default_config_path_with(cfg!(windows), env);
    let configured = get(m, "config")
        .map(PathBuf::from)
        .or_else(|| env("NOFY_CONFIG").map(PathBuf::from));
    let path = configured.clone().or(default_path);
    let config = match path {
        Some(path) if path.exists() || configured.is_some() => {
            toml::from_str::<Config>(&std::fs::read_to_string(path)?)
                .map_err(|_| Error::new("local_input", "invalid client TOML configuration"))?
        }
        _ => Config::default(),
    };
    let name = profile_name(m);
    let profile = match config.profiles.get(&name) {
        Some(p) => p.clone(),
        None if name == "local" && config.profiles.is_empty() => Profile::default(),
        None => {
            return Err(Error::new(
                "local_input",
                "selected client profile does not exist",
            ));
        }
    };
    if profile.token_env.is_some() && profile.token_file.is_some() {
        return Err(Error::new(
            "local_input",
            "profile must choose token_env or token_file",
        ));
    }
    let endpoint = get(m, "endpoint")
        .or(profile.endpoint)
        .or_else(|| env("NOFY_ENDPOINT"))
        .unwrap_or_else(|| "http://127.0.0.1:7331".into());
    let timeout = get(m, "timeout")
        .or_else(|| env("NOFY_TIMEOUT"))
        .unwrap_or_else(|| "30".into())
        .parse::<f64>()
        .ok()
        .filter(|n| n.is_finite() && *n > 0.0 && *n <= 86400.0)
        .ok_or_else(|| {
            Error::new(
                "local_input",
                "timeout must be positive and at most 86400 seconds",
            )
        })?;
    let timeout = Duration::from_secs_f64(timeout);
    let token = if http_mcp {
        None
    } else {
        let explicit_env = get(m, "token_env");
        let explicit_file = get(m, "token_file").map(PathBuf::from);
        let (token_env, token_file) = if explicit_env.is_some() || explicit_file.is_some() {
            (explicit_env, explicit_file)
        } else if profile.token_env.is_some() || profile.token_file.is_some() {
            (profile.token_env, profile.token_file)
        } else {
            (
                env("NOFY_TOKEN_ENV"),
                env("NOFY_TOKEN_FILE").map(PathBuf::from),
            )
        };
        if token_env.is_some() && token_file.is_some() {
            return Err(Error::new("local_input", "choose one access token source"));
        }
        if let Some(path) = token_file {
            Some(private_text(&path)?)
        } else {
            let env_name = token_env.unwrap_or_else(|| "NOFY_ACCESS_TOKEN".into());
            match std::env::var(&env_name) {
                Ok(token) => Some(Zeroizing::new(token)),
                Err(std::env::VarError::NotPresent) => None,
                Err(_) => {
                    return Err(Error::new(
                        "local_input",
                        "access token environment must be UTF-8",
                    ));
                }
            }
        }
    };
    let mut engine = Engine::new(KernelClient::new_zeroized(&endpoint, token, timeout)?);
    engine.offline = m.try_get_one::<bool>("offline").ok().flatten() == Some(&true);
    let format = get(m, "format")
        .or(profile.format)
        .or_else(|| env("NOFY_FORMAT"))
        .unwrap_or_else(|| "json".into());
    if !matches!(format.as_str(), "json" | "text") {
        return Err(Error::new("local_input", "format must be json or text"));
    }
    Ok(Settings {
        engine,
        format,
        timeout,
        profile_name: name,
        endpoint,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn resolve(is_windows: bool, vars: &[(&str, &str)]) -> Option<PathBuf> {
        let map: BTreeMap<&str, &str> = vars.iter().copied().collect();
        default_config_path_with(is_windows, |k| map.get(k).map(|v| (*v).to_owned()))
    }

    #[test]
    fn windows_default_config_prefers_xdg_then_appdata_then_userprofile() {
        assert_eq!(
            resolve(
                true,
                &[
                    ("APPDATA", r"C:\Users\Alice\AppData\Roaming"),
                    ("USERPROFILE", r"C:\Users\Alice"),
                ]
            ),
            Some(
                PathBuf::from(r"C:\Users\Alice\AppData\Roaming")
                    .join("nofy")
                    .join("config.toml")
            )
        );
        assert_eq!(
            resolve(true, &[("APPDATA", ""), ("USERPROFILE", r"C:\Users\Alice")]),
            Some(
                PathBuf::from(r"C:\Users\Alice")
                    .join(".config")
                    .join("nofy")
                    .join("config.toml")
            )
        );
        assert_eq!(
            resolve(
                true,
                &[
                    ("XDG_CONFIG_HOME", r"D:\custom-config"),
                    ("APPDATA", r"C:\Users\Alice\AppData\Roaming"),
                ]
            ),
            Some(
                PathBuf::from(r"D:\custom-config")
                    .join("nofy")
                    .join("config.toml")
            )
        );
        assert_eq!(resolve(true, &[]), None);
    }

    #[test]
    fn unix_default_config_uses_xdg_or_home_and_ignores_windows_vars() {
        assert_eq!(
            resolve(
                false,
                &[
                    ("HOME", "/home/alice"),
                    ("APPDATA", r"C:\Users\Alice\AppData\Roaming"),
                ]
            ),
            Some(PathBuf::from("/home/alice/.config/nofy/config.toml"))
        );
        assert_eq!(
            resolve(
                false,
                &[
                    ("XDG_CONFIG_HOME", "/etc/xdg-custom"),
                    ("HOME", "/home/alice")
                ]
            ),
            Some(PathBuf::from("/etc/xdg-custom/nofy/config.toml"))
        );
        assert_eq!(resolve(false, &[("USERPROFILE", r"C:\Users\Alice")]), None);
    }

    #[test]
    fn private_text_reads_private_file_and_rejects_directories_and_links() {
        let dir = tempfile::tempdir().unwrap();
        let private_dir = dir.path().join("private");
        let _guard = nofy_fs::private::ensure_private_dir(&private_dir).unwrap();
        let secret = private_dir.join("token.txt");
        std::fs::write(&secret, "super-secret\r\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o644)).unwrap();
            let err = private_text(&secret).unwrap_err();
            assert_eq!(err.code, "local_input");
            std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert_eq!(private_text(&secret).unwrap().as_str(), "super-secret");
        assert_eq!(private_text(&private_dir).unwrap_err().code, "local_input");
        #[cfg(unix)]
        {
            let link = private_dir.join("token-link.txt");
            std::os::unix::fs::symlink(&secret, &link).unwrap();
            assert_eq!(private_text(&link).unwrap_err().code, "local_input");
        }
    }
}

use crate::{browser_detect, screen, InvokeError};
use duetforge_browser::driver::DriverConfig;
use duetforge_core::Config;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{fs, io::Write, path::PathBuf};

#[derive(Debug, Clone, clap::Parser, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetupArgs {
    #[arg(long, default_value = "auto", value_parser = ["auto", "chrome", "chromium", "opera", "cdp"])]
    browser: String,
    #[arg(long, default_value = "auto", value_parser = ["auto", "native", "virtual", "headless"])]
    display: String,
    #[arg(long, help = "Loopback CDP endpoint for a dedicated browser")]
    attach: Option<String>,
}

fn endpoint(value: &str) -> Result<String, InvokeError> {
    let value = value.trim_end_matches('/');
    let valid = ["http://127.0.0.1:", "http://localhost:", "http://[::1]:"]
        .iter()
        .any(|prefix| {
            value.strip_prefix(prefix).is_some_and(|port| {
                port.bytes().all(|c| c.is_ascii_digit()) && port.parse::<u16>().is_ok_and(|p| p > 0)
            })
        });
    if !valid {
        return Err(InvokeError::invalid(
            "Use a local CDP endpoint such as http://127.0.0.1:9222",
        ));
    }
    Ok(value.to_owned())
}

fn config_path(core: &Config) -> PathBuf {
    core.home.join("browser.toml")
}

fn io_error(err: impl std::fmt::Display) -> InvokeError {
    InvokeError::invalid(format!("Browser configuration: {err}"))
}

pub(crate) fn save(mut args: SetupArgs) -> Result<Value, InvokeError> {
    let core = Config::load();
    if args.attach.is_some() && args.browser == "auto" {
        args.browser = "cdp".into();
    }
    if args.browser == "cdp" {
        args.attach = Some(endpoint(
            &args
                .attach
                .take()
                .or_else(duetforge_browser::driver::attach_from_env)
                .ok_or_else(|| {
                    InvokeError::invalid("Provide --attach or DUETFORGE_BROWSER_ATTACH")
                })?,
        )?);
    }
    let mut cfg = crate::integration::browser_driver_config(&core, None, None, false);
    cfg.attach = None;
    resolve(&args, &mut cfg, false)?;
    let path = config_path(&core);
    duetforge_workspace::initialize_home(&core.home).map_err(io_error)?;
    let mut file = tempfile::NamedTempFile::new_in(&core.home).map_err(io_error)?;
    file.write_all(toml::to_string(&args).map_err(io_error)?.as_bytes())
        .map_err(io_error)?;
    file.persist(&path).map_err(io_error)?;
    let display = if cfg.attach.is_some() {
        "attached"
    } else if cfg.headless {
        "headless"
    } else if cfg.window_bounds.is_some() {
        "virtual"
    } else {
        "native"
    };
    Ok(
        json!({"os":std::env::consts::OS, "config":path, "browser":args.browser,
        "executable":cfg.chromium, "display":display, "bounds":cfg.window_bounds,
        "next":"duetforge login"}),
    )
}

pub(crate) fn apply(core: &Config, cfg: &mut DriverConfig, login: bool) -> Result<(), InvokeError> {
    cfg.chromium_args.retain(|arg| arg != "--no-sandbox");
    if let Some(value) = cfg.attach.as_deref() {
        cfg.attach = Some(endpoint(value)?);
        return Ok(());
    }
    let raw = match fs::read_to_string(config_path(core)) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(io_error(e)),
    };
    let args = toml::from_str(&raw).map_err(io_error)?;
    resolve(&args, cfg, login)
}

fn resolve(args: &SetupArgs, cfg: &mut DriverConfig, login: bool) -> Result<(), InvokeError> {
    if args.browser == "cdp" && cfg.chromium.is_none() {
        if args.display != "auto" || cfg.headless {
            return Err(InvokeError::invalid(
                "An attached browser controls its own display",
            ));
        }
        cfg.attach =
            Some(endpoint(args.attach.as_deref().ok_or_else(|| {
                InvokeError::invalid("Missing CDP endpoint")
            })?)?);
        return Ok(());
    }
    if args.attach.is_some() && args.browser != "cdp" {
        return Err(InvokeError::invalid(
            "--attach requires --browser cdp or auto",
        ));
    }
    if cfg.chromium.is_none() {
        cfg.chromium = Some(browser_detect::detect(&args.browser).map_err(InvokeError::invalid)?);
    }
    if !login && !cfg.headless {
        match args.display.as_str() {
            "headless" => cfg.headless = true,
            "native" => (),
            "auto" if std::env::var_os("DUETFORGE_DISPLAY_BOUNDS").is_none() => {
                cfg.window_bounds = screen::placement().ok();
            }
            "virtual" | "auto" => {
                cfg.window_bounds = Some(screen::placement().map_err(InvokeError::invalid)?)
            }
            _ => return Err(InvokeError::invalid("Invalid display adapter")),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_validates_environment_endpoint_before_attach() {
        let core = Config::load();
        let mut cfg = crate::integration::browser_driver_config(&core, None, None, false);
        cfg.attach = Some("http://example.org:9222".into());
        assert!(apply(&core, &mut cfg, false).is_err());
        cfg.attach = Some("http://localhost:9222/".into());
        apply(&core, &mut cfg, false).unwrap();
        assert_eq!(cfg.attach.as_deref(), Some("http://localhost:9222"));
    }

    #[test]
    fn setup_only_stores_local_cdp_endpoints() {
        assert_eq!(
            endpoint("http://127.0.0.1:9333/").unwrap(),
            "http://127.0.0.1:9333"
        );
        for bad in [
            "http://example.org:9222",
            "http://localhost:0",
            "http://localhost.example.org:9222",
            "http://127.0.0.1:9000/?debug=1",
        ] {
            assert!(endpoint(bad).is_err());
        }
    }
}

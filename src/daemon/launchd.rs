use anyhow::{anyhow, Context, Result};
use std::fs;
use std::path::PathBuf;
use std::process::Command;

pub(crate) const LAUNCHD_LABEL: &str = "com.cwm.daemon";

/// seconds launchd waits before restarting the daemon after a failed exit
const THROTTLE_INTERVAL_SECS: u32 = 30;

fn get_plist_path() -> Result<PathBuf> {
    let home = dirs::home_dir().ok_or_else(|| anyhow!("Could not determine home directory"))?;
    Ok(home
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{}.plist", LAUNCHD_LABEL)))
}

/// default file that receives the daemon's stdout/stderr when run by launchd
pub fn default_log_path() -> Result<PathBuf> {
    Ok(crate::config::ensure_cwm_dir()?.join("daemon.log"))
}

/// escape a value for use inside a plist <string> element
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// options baked into the launchd plist
struct PlistOptions<'a> {
    bin_path: &'a str,
    /// passed to the daemon as `--log`
    log_path: Option<&'a str>,
    /// passed to cwm as `--config`
    config_path: Option<&'a str>,
    /// where launchd writes stdout/stderr (catches errors that happen before
    /// the daemon's own logging is set up)
    output_path: &'a str,
}

fn generate_plist(opts: &PlistOptions) -> String {
    let mut program_args = vec![opts.bin_path];
    if let Some(config) = opts.config_path {
        program_args.extend(["--config", config]);
    }
    program_args.extend(["daemon", "run-foreground"]);
    if let Some(log) = opts.log_path {
        program_args.extend(["--log", log]);
    }

    let args = program_args
        .iter()
        .map(|a| format!("        <string>{}</string>", xml_escape(a)))
        .collect::<Vec<_>>()
        .join("\n");

    let output = xml_escape(opts.output_path);

    // KeepAlive{SuccessfulExit=false}: restart after a crash or failed start
    // (throttled), but not after a clean `cwm daemon stop`
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
{args}
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>ThrottleInterval</key>
    <integer>{throttle}</integer>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>StandardOutPath</key>
    <string>{output}</string>
    <key>StandardErrorPath</key>
    <string>{output}</string>
</dict>
</plist>
"#,
        label = LAUNCHD_LABEL,
        args = args,
        throttle = THROTTLE_INTERVAL_SECS,
        output = output,
    )
}

fn is_loaded() -> bool {
    let output = Command::new("launchctl")
        .args(["list", LAUNCHD_LABEL])
        .output();

    match output {
        Ok(o) => o.status.success(),
        Err(_) => false,
    }
}

fn launchctl_load(plist_path: &PathBuf) -> Result<()> {
    let status = Command::new("launchctl")
        .args(["load", "-w"])
        .arg(plist_path)
        .status()
        .context("Failed to run launchctl load")?;

    if !status.success() {
        return Err(anyhow!("launchctl load failed"));
    }
    Ok(())
}

fn launchctl_unload(plist_path: &PathBuf) -> Result<()> {
    let status = Command::new("launchctl")
        .args(["unload", "-w"])
        .arg(plist_path)
        .status()
        .context("Failed to run launchctl unload")?;

    if !status.success() {
        return Err(anyhow!("launchctl unload failed"));
    }
    Ok(())
}

/// Install the daemon to run on login via launchd
pub fn install(
    bin_path: Option<String>,
    log_path: Option<String>,
    config_path: Option<PathBuf>,
) -> Result<()> {
    let plist_path = get_plist_path()?;

    // resolve binary path
    let bin = if let Some(path) = bin_path {
        PathBuf::from(path)
    } else {
        std::env::current_exe().context("Failed to get current executable path")?
    };

    if !bin.exists() {
        return Err(anyhow!("Binary not found: {}", bin.display()));
    }

    // launchd needs absolute paths
    let bin = fs::canonicalize(&bin).unwrap_or(bin);
    let bin_str = bin
        .to_str()
        .ok_or_else(|| anyhow!("Binary path contains invalid UTF-8"))?;

    let config_path = config_path.map(|p| fs::canonicalize(&p).unwrap_or(p));
    let config_str = config_path
        .as_ref()
        .map(|p| {
            p.to_str()
                .ok_or_else(|| anyhow!("Config path contains invalid UTF-8"))
        })
        .transpose()?;

    let output_path = match log_path {
        Some(ref log) => PathBuf::from(log),
        None => default_log_path()?,
    };
    let output_str = output_path
        .to_str()
        .ok_or_else(|| anyhow!("Log path contains invalid UTF-8"))?;

    // unload existing if loaded
    if is_loaded() {
        println!("Unloading existing daemon...");
        let _ = launchctl_unload(&plist_path);
    }

    // ensure LaunchAgents directory exists
    if let Some(parent) = plist_path.parent() {
        fs::create_dir_all(parent).context("Failed to create LaunchAgents directory")?;
    }

    // generate and write plist
    let plist_content = generate_plist(&PlistOptions {
        bin_path: bin_str,
        log_path: log_path.as_deref(),
        config_path: config_str,
        output_path: output_str,
    });
    fs::write(&plist_path, &plist_content)
        .with_context(|| format!("Failed to write plist to {}", plist_path.display()))?;

    println!("Created: {}", plist_path.display());

    // load the agent
    launchctl_load(&plist_path)?;

    println!("Daemon installed and loaded");
    println!("  Binary: {}", bin.display());
    if let Some(config) = config_str {
        println!("  Config: {}", config);
    }
    println!("  Log: {}", output_path.display());
    println!("\nThe daemon will start automatically on login");
    println!("Use 'cwm daemon status' to check if it's running");
    println!(
        "\nThe daemon needs Accessibility permission for this exact binary:\n  \
         System Settings > Privacy & Security > Accessibility > add {}\n\
         Until it is granted the daemon waits (see the log above).",
        bin.display()
    );

    if is_build_artifact(&bin) {
        println!(
            "\nWarning: {} is a cargo build output. macOS ties the permission to the exact\n\
             binary, so every rebuild revokes it and the daemon will stop working.\n\
             Install a stable copy with 'cwm install' and run 'cwm daemon install' from it.",
            bin.display()
        );
    }

    Ok(())
}

/// true if the binary lives in a cargo target directory
fn is_build_artifact(bin: &std::path::Path) -> bool {
    let s = bin.to_string_lossy();
    s.contains("/target/debug/") || s.contains("/target/release/")
}

/// Uninstall the daemon from login items
pub fn uninstall() -> Result<()> {
    let plist_path = get_plist_path()?;

    if !plist_path.exists() {
        println!("Daemon is not installed");
        return Ok(());
    }

    // unload if loaded
    if is_loaded() {
        println!("Unloading daemon...");
        launchctl_unload(&plist_path)?;
    }

    // remove plist file
    fs::remove_file(&plist_path)
        .with_context(|| format!("Failed to remove {}", plist_path.display()))?;

    println!("Daemon uninstalled");
    println!("Removed: {}", plist_path.display());

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts<'a>(
        bin: &'a str,
        log: Option<&'a str>,
        config: Option<&'a str>,
        output: &'a str,
    ) -> PlistOptions<'a> {
        PlistOptions {
            bin_path: bin,
            log_path: log,
            config_path: config,
            output_path: output,
        }
    }

    fn basic() -> String {
        generate_plist(&opts("/usr/local/bin/cwm", None, None, "/tmp/out.log"))
    }

    /// text following `key` up to the next <key> (or end)
    fn value_after<'a>(plist: &'a str, key: &str) -> &'a str {
        let tag = format!("<key>{}</key>", key);
        let start = plist.find(&tag).unwrap() + tag.len();
        let rest = &plist[start..];
        match rest.find("<key>") {
            Some(end) => &rest[..end],
            None => rest,
        }
    }

    #[test]
    fn test_generate_plist_basic() {
        let plist = basic();

        assert!(plist.starts_with("<?xml version=\"1.0\""));
        assert!(plist.contains("<!DOCTYPE plist"));
        assert!(plist.contains("<plist version=\"1.0\">"));
        assert!(plist.contains("</plist>"));
        assert!(plist.contains("<key>Label</key>"));
        assert!(plist.contains(&format!("<string>{}</string>", LAUNCHD_LABEL)));
        assert!(plist.contains("<string>/usr/local/bin/cwm</string>"));
        assert!(plist.contains("<string>daemon</string>"));
        assert!(plist.contains("<string>run-foreground</string>"));
    }

    #[test]
    fn test_generate_plist_run_at_load() {
        assert!(value_after(&basic(), "RunAtLoad").contains("<true/>"));
    }

    #[test]
    fn test_generate_plist_keep_alive_restarts_only_on_failure() {
        let plist = basic();
        // KeepAlive must be a dict, not a bare boolean
        let keep_alive = value_after(&plist, "KeepAlive");
        assert!(keep_alive.trim_start().starts_with("<dict>"));
        assert!(value_after(&plist, "SuccessfulExit").contains("<false/>"));
        assert!(value_after(&plist, "ThrottleInterval")
            .contains(&format!("<integer>{}</integer>", THROTTLE_INTERVAL_SECS)));
    }

    #[test]
    fn test_generate_plist_redirects_output() {
        let plist = basic();
        assert!(value_after(&plist, "StandardOutPath").contains("<string>/tmp/out.log</string>"));
        assert!(value_after(&plist, "StandardErrorPath").contains("<string>/tmp/out.log</string>"));
    }

    #[test]
    fn test_generate_plist_without_log_or_config() {
        let plist = basic();
        assert!(!plist.contains("--log"));
        assert!(!plist.contains("--config"));
    }

    #[test]
    fn test_generate_plist_program_arguments_order() {
        let plist = generate_plist(&opts(
            "/usr/local/bin/cwm",
            Some("/tmp/log.txt"),
            Some("/Users/me/cwm.json"),
            "/tmp/out.log",
        ));
        let args = value_after(&plist, "ProgramArguments");

        let order = [
            "<string>/usr/local/bin/cwm</string>",
            "<string>--config</string>",
            "<string>/Users/me/cwm.json</string>",
            "<string>daemon</string>",
            "<string>run-foreground</string>",
            "<string>--log</string>",
            "<string>/tmp/log.txt</string>",
        ];
        let positions: Vec<usize> = order.iter().map(|s| args.find(s).unwrap()).collect();
        assert!(positions.windows(2).all(|w| w[0] < w[1]), "{}", args);
    }

    #[test]
    fn test_generate_plist_paths_with_spaces() {
        let plist = generate_plist(&opts(
            "/Users/test user/bin/cwm",
            Some("/Users/test/Library/Logs/cwm log.txt"),
            None,
            "/tmp/out.log",
        ));
        assert!(plist.contains("<string>/Users/test user/bin/cwm</string>"));
        assert!(plist.contains("<string>/Users/test/Library/Logs/cwm log.txt</string>"));
    }

    #[test]
    fn test_generate_plist_escapes_xml() {
        let plist = generate_plist(&opts("/Users/a&b/<cwm>", None, None, "/tmp/a&b.log"));
        assert!(plist.contains("<string>/Users/a&amp;b/&lt;cwm&gt;</string>"));
        assert!(plist.contains("<string>/tmp/a&amp;b.log</string>"));
        assert!(!plist.contains("a&b"));
    }

    #[test]
    fn test_xml_escape() {
        assert_eq!(xml_escape("plain"), "plain");
        assert_eq!(xml_escape(r#"<a&'">"#), "&lt;a&amp;&apos;&quot;&gt;");
    }

    #[test]
    fn test_is_build_artifact() {
        assert!(is_build_artifact(std::path::Path::new(
            "/Users/me/proj/target/debug/cwm"
        )));
        assert!(is_build_artifact(std::path::Path::new(
            "/Users/me/proj/target/release/cwm"
        )));
        assert!(!is_build_artifact(std::path::Path::new(
            "/Users/me/.local/bin/cwm"
        )));
    }

    #[test]
    fn test_launchd_label_constant() {
        assert_eq!(LAUNCHD_LABEL, "com.cwm.daemon");
    }

    #[test]
    fn test_get_plist_path() {
        let path = get_plist_path().unwrap();
        let path_str = path.to_string_lossy();
        assert!(path_str.contains("LaunchAgents"));
        assert!(path_str.ends_with("com.cwm.daemon.plist"));
    }
}

//! `PortOwner` (`cli/src/services/port-owner.ts`): best effort, names the process listening on a TCP port so a
//! failed bind can say who holds it: `lsof` and `ps` on Unix, `netstat -ano` and `tasklist` on Windows (2.6.4,
//! #72318). On Windows a port in one of its excluded ranges is named as reserved instead, and the remedy for a held
//! port suggests ending a stuck ocd or bun process.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// `PID <pid> (<command>)`, `PID <pid>`, or `None` when no listener matches.
pub fn describe(port: u16, hostname: Option<&str>) -> Option<String> {
    if cfg!(windows) {
        let netstat = run("netstat", &["-ano"]);
        let pid = windows_listeners(&netstat)
            .into_iter()
            .find(|l| l.port == port.to_string() && matches(&l.address, hostname))
            .map(|l| l.pid)?;
        let tasklist = run("tasklist", &["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"]);
        return Some(match tasklist_image(&tasklist) {
            Some(image) => format!("PID {pid} ({image})"),
            None => format!("PID {pid}"),
        });
    }
    let lsof = run("lsof", &["-nP", &format!("-iTCP:{port}"), "-sTCP:LISTEN", "-Fpn"]);
    let pid = listeners(&lsof).into_iter().find(|(_, address)| matches(address, hostname)).map(|(pid, _)| pid)?;
    let command = run("ps", &["-o", "command=", "-p", &pid]).split_whitespace().collect::<Vec<_>>().join(" ");
    if command.is_empty() {
        return Some(format!("PID {pid}"));
    }
    let chars: Vec<char> = command.chars().collect();
    let shown = if chars.len() > 200 { format!("{}…", chars[..199].iter().collect::<String>()) } else { command };
    Some(format!("PID {pid} ({shown})"))
}

/// `PortOwner.reserved`: Windows refuses to bind a port in one of its excluded ranges (Hyper-V, WinNAT, WSL), which
/// looks like a port another process holds. The range holding `port`, like "19405-19504"; `None` elsewhere.
pub fn reserved(port: u16, hostname: Option<&str>) -> Option<String> {
    if !cfg!(windows) {
        return None;
    }
    let host = hostname.map(|h| h.strip_prefix('[').and_then(|x| x.strip_suffix(']')).unwrap_or(h)).unwrap_or("");
    let family = if host.parse::<std::net::Ipv6Addr>().is_ok() { "ipv6" } else { "ipv4" };
    let output = run("netsh", &["interface", family, "show", "excludedportrange", "protocol=tcp"]);
    excluded_range(&output, port)
}

/// The excluded range of `netsh … show excludedportrange` output holding `port`. Only the rows of numbers count:
/// netsh localizes its headings.
fn excluded_range(output: &str, port: u16) -> Option<String> {
    static ROW: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"^\s*(\d+)\s+(\d+)(?:\s+\*)?\s*$").unwrap());
    output.split('\n').find_map(|line| {
        let c = ROW.captures(line.trim_end_matches('\r'))?;
        let (start, end) = (c[1].parse::<u64>().ok()?, c[2].parse::<u64>().ok()?);
        if start > port as u64 || port as u64 > end {
            return None;
        }
        Some(if c[1] == c[2] { c[1].to_string() } else { format!("{}-{}", &c[1], &c[2]) })
    })
}

/// `PortOwner.remedy`: what to do about a port the service can't bind. On Windows the usual holder is a server that
/// stopped responding, so a new service can't take it over; name the process to end.
pub fn remedy(owner: Option<&str>) -> String {
    remedy_for(owner, cfg!(windows))
}

fn remedy_for(owner: Option<&str>, windows: bool) -> String {
    const CONFIGURE: &str = "Configure another port with `ocd service set port <port>` and start the service again.";
    static HOLDER: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"^PID (\d+)(?: \((.+)\))?$").unwrap());
    static OURS: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)^(ocd.*|opencode.*|bun)\.exe$").unwrap());
    let holder = owner.and_then(|o| HOLDER.captures(o));
    let image = holder.as_ref().and_then(|h| h.get(2)).map(|m| m.as_str());
    if !windows || image.is_some_and(|i| !OURS.is_match(i)) {
        return CONFIGURE.into();
    }
    let configure = "configure another port with `ocd service set port <port>`. Then start the service again.";
    let Some(holder) = holder else {
        return format!("If an ocd process stopped responding, end ocd.exe or bun.exe in Task Manager's Details tab, or {configure}");
    };
    let end = format!("end it in Task Manager's Details tab or with `taskkill /PID {} /F`", &holder[1]);
    // Without the image name (tasklist failed), the PID may or may not be ocd.
    if image.is_none_or(|i| i.eq_ignore_ascii_case("bun.exe")) {
        return format!("If it is an ocd process that stopped responding, {end}; otherwise {configure}");
    }
    format!("It is likely an ocd process that stopped responding: {end}, or {configure}")
}

/// Run a command with a 1 s timeout and a 1 MiB output cap (`netstat -ano` lists every socket); its trimmed stdout on
/// exit 0, else "".
fn run(command: &str, args: &[&str]) -> String {
    let Ok(mut child) = Command::new(command).args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn() else {
        return String::new();
    };
    let deadline = Instant::now() + Duration::from_secs(1);
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let Some(status) = status.filter(|s| s.success()) else { return String::new() };
    const LIMIT: u64 = 1024 * 1024;
    let mut out = Vec::new();
    if let Some(mut stdout) = child.stdout.take() {
        use std::io::Read;
        let _ = stdout.by_ref().take(LIMIT).read_to_end(&mut out);
    }
    if out.len() as u64 >= LIMIT {
        return String::new();
    }
    let _ = status;
    String::from_utf8_lossy(&out).trim().to_string()
}

/// `lsof -F pn` output → `(pid, address)` of each listener (`[...]` stripped around IPv6 addresses).
fn listeners(output: &str) -> Vec<(String, String)> {
    let mut found = vec![];
    let mut pid: Option<String> = None;
    for line in output.split('\n') {
        if let Some(p) = line.strip_prefix('p') {
            pid = (!p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())).then(|| p.to_string());
        }
        if let Some(n) = line.strip_prefix('n')
            && let Some(pid) = &pid
        {
            let address = match n.rfind(':') {
                Some(i) => &n[..i],
                None => "",
            };
            let address = address.strip_prefix('[').and_then(|a| a.strip_suffix(']')).unwrap_or(address);
            found.push((pid.clone(), address.to_string()));
        }
    }
    found
}

/// A listening socket of `netstat -ano`.
#[derive(Debug, PartialEq)]
struct WindowsListener {
    pid: String,
    port: String,
    address: String,
}

/// `netstat -ano` rows are protocol, local address, foreign address, state and PID. The state is localized, but a
/// listening socket's foreign port is always 0. Wildcard addresses become `*`, as lsof prints them.
fn windows_listeners(output: &str) -> Vec<WindowsListener> {
    output
        .split('\n')
        .filter_map(|line| {
            let columns: Vec<&str> = line.split_whitespace().collect();
            let local = *columns.get(1)?;
            let pid = *columns.last()?;
            if columns[0] != "TCP" || !columns.get(2).is_some_and(|f| f.ends_with(":0")) || pid.is_empty() || !pid.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let colon = local.rfind(':')?;
            let address = &local[..colon];
            let address = address.strip_prefix('[').and_then(|a| a.strip_suffix(']')).unwrap_or(address);
            let address = if address == "0.0.0.0" || address == "::" { "*" } else { address };
            Some(WindowsListener { pid: pid.to_string(), port: local[colon + 1..].to_string(), address: address.to_string() })
        })
        .collect()
}

/// The image name of `tasklist /FO CSV /NH` output: its first quoted field.
fn tasklist_image(output: &str) -> Option<String> {
    let rest = output.strip_prefix('"')?;
    let end = rest.find('"')?;
    (end > 0).then(|| rest[..end].to_string())
}

/// lsof shows wildcard listeners as `*`; those also hold the port for any specific address.
fn matches(address: &str, hostname: Option<&str>) -> bool {
    let host = hostname.map(|h| h.strip_prefix('[').and_then(|x| x.strip_suffix(']')).unwrap_or(h));
    let Some(host) = host else { return true };
    if host.parse::<std::net::IpAddr>().is_err() || host == "0.0.0.0" || host == "::" {
        return true;
    }
    address == "*" || address == host
}

/// The message for a managed-service port held by someone else, or (on Windows) inside a range Windows reserves.
pub fn in_use_message(port: u16, hostname: &str) -> String {
    let owner = describe(port, Some(hostname));
    let range = if owner.is_none() { reserved(port, Some(hostname)) } else { None };
    match range {
        Some(range) => format!(
            "Managed service port {port} on {hostname} is in a range Windows reserves ({range}). Configure another port with `ocd service set port <port>` and start the service again."
        ),
        None => format!(
            "Managed service port {port} on {hostname} is already in use by {}. {}",
            owner.as_deref().unwrap_or("another process"),
            remedy(owner.as_deref())
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lsof_listeners() {
        let out = "p123\nf3\nn*:4096\np456\nn127.0.0.1:4096\nn[::1]:4096\npabc\nn10.0.0.1:4096";
        assert_eq!(
            listeners(out),
            vec![("123".into(), "*".into()), ("456".into(), "127.0.0.1".into()), ("456".into(), "::1".into())]
        );
    }

    #[test]
    fn wildcards_and_names_match_any_listener() {
        assert!(matches("10.0.0.1", Some("localhost")));
        assert!(matches("10.0.0.1", Some("0.0.0.0")));
        assert!(matches("10.0.0.1", Some("[::]")));
        assert!(matches("*", Some("127.0.0.1")));
        assert!(matches("::1", Some("[::1]")));
        assert!(!matches("127.0.0.2", Some("127.0.0.1")));
        assert!(matches("x", None));
    }

    /// `service.test.ts` "port owner names the listening process": lsof on Unix, netstat and tasklist on Windows.
    #[test]
    fn names_the_process_holding_a_port() {
        if !cfg!(windows) && std::process::Command::new("lsof").arg("-v").output().is_err() {
            return;
        }
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let me = std::process::id().to_string();
        match describe(port, Some("127.0.0.1")) {
            Some(text) => assert!(text.starts_with(&format!("PID {me}")), "{text}"),
            None => {} // lsof may be unable to see sockets in a sandbox
        }
        let message = in_use_message(1, "127.0.0.1");
        assert!(message.contains("in use by another process") || message.contains("in use by PID") || message.contains("Windows reserves"), "{message}");
        assert!(message.contains("ocd service set port <port>"), "{message}");
    }

    /// "port owner is unknown for a free port", on every platform.
    #[test]
    fn a_free_port_has_no_owner() {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        assert_eq!(describe(port, Some("127.0.0.1")), None);
        assert_eq!(reserved(port, Some("127.0.0.1")), None);
    }

    #[test]
    fn parses_netstat_listeners() {
        let out = "\r\nActive Connections\r\n\r\n  Proto  Local Address          Foreign Address        State           PID\r\n  TCP    0.0.0.0:135            0.0.0.0:0              LISTENING       1052\r\n  TCP    127.0.0.1:4096         0.0.0.0:0              ABHÖREN         20788\r\n  TCP    127.0.0.1:4096         127.0.0.1:50000        ESTABLISHED     20788\r\n  TCP    [::]:445               [::]:0                 LISTENING       4\r\n  TCP    [::1]:4097             [::]:0                 LISTENING       77\r\n  UDP    0.0.0.0:500            *:*                                    3000\r\n";
        let found = windows_listeners(out);
        let row = |pid: &str, port: &str, address: &str| WindowsListener { pid: pid.into(), port: port.into(), address: address.into() };
        assert_eq!(found, vec![row("1052", "135", "*"), row("20788", "4096", "127.0.0.1"), row("4", "445", "*"), row("77", "4097", "::1")]);
        assert!(matches(&found[0].address, Some("127.0.0.1")));
        assert!(!matches(&found[3].address, Some("127.0.0.1")));
        assert_eq!(tasklist_image("\"opencode-cli.exe\",\"20788\",\"Console\",\"1\",\"41,120 K\"\r\n").as_deref(), Some("opencode-cli.exe"));
        assert_eq!(tasklist_image("INFO: No tasks are running which match the specified criteria."), None);
    }

    /// "port owner names the range Windows reserves a port in": the excluded ranges as netsh prints them, headings
    /// localized and administered ranges starred.
    #[test]
    fn finds_the_excluded_range_holding_a_port() {
        let out = "\r\nProtocol tcp Port Exclusion Ranges\r\n\r\nStart Port    End Port\r\n----------    --------\r\n      5357        5357\r\n     19405       19504\r\n     50000       50059     *\r\n\r\n* - Administered port exclusions.\r\n";
        assert_eq!(excluded_range(out, 5357).as_deref(), Some("5357"));
        assert_eq!(excluded_range(out, 19405).as_deref(), Some("19405-19504"));
        assert_eq!(excluded_range(out, 19504).as_deref(), Some("19405-19504"));
        assert_eq!(excluded_range(out, 50010).as_deref(), Some("50000-50059"));
        assert_eq!(excluded_range(out, 19505), None);
        assert_eq!(excluded_range("Startport   Endport\n----\n", 1), None);
    }

    /// "port owner remedy names the OpenCode process to end on Windows", with ocd's own image names.
    #[test]
    fn remedy_names_the_process_to_end_on_windows() {
        let remedy = |owner: Option<&str>| remedy_for(owner, true);
        assert!(remedy(Some("PID 20788 (ocd.exe)")).contains("taskkill /PID 20788 /F"));
        assert!(remedy(Some("PID 20788 (ocd.exe)")).starts_with("It is likely an ocd process"));
        assert!(remedy(Some("PID 20788 (opencode-cli.exe)")).starts_with("It is likely an ocd process"));
        assert!(remedy(Some("PID 20788 (bun.exe)")).starts_with("If it is an ocd process"));
        assert!(remedy(Some("PID 20788 (bun.exe)")).contains("taskkill /PID 20788 /F"));
        assert!(remedy(Some("PID 20788")).starts_with("If it is an ocd process"));
        assert!(remedy(Some("PID 20788")).contains("taskkill /PID 20788 /F"));
        assert!(remedy(None).contains("ocd.exe or bun.exe in Task Manager"));
        assert_eq!(remedy(Some("PID 4 (System)")), "Configure another port with `ocd service set port <port>` and start the service again.");
        for owner in [None, Some("PID 20788"), Some("PID 20788 (ocd.exe)"), Some("PID 20788 (bun.exe)")] {
            assert!(remedy(owner).contains("ocd service set port <port>"));
        }
        // Elsewhere the remedy is always the port setting.
        assert_eq!(remedy_for(Some("PID 20788 (ocd.exe)"), false), "Configure another port with `ocd service set port <port>` and start the service again.");
    }
}

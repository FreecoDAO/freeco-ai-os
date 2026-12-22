//! Which approval-gated calls may skip the question.
//!
//! Three rules, checked in this order by the approval gate:
//!
//! 1. **Deny list.** Tools in `ALWAYS_ASK_TOOLS`, shell calls that start an
//!    interpreter, raise privileges, delete, reach the network or touch a
//!    secret, and any command with shell metacharacters. These always ask.
//!    They are never auto-allowed and never remembered, whatever grants exist.
//! 2. **Read-only commands.** `shell_exec` of a plain read-only command
//!    (`ls`, `cat`, `grep`...) runs without asking.
//! 3. **Allowances.** The owner clicked "Allow for this conversation" on an
//!    earlier call with the same agent, conversation (session), tool and
//!    command prefix ([`remember_prefix`]). Allowances live in memory only,
//!    expire after a fixed time, end with the conversation, and can be
//!    revoked at any time. Nothing is ever allowed globally.
//!
//! Commands are read the way `shell_exec` runs them in allowlist mode:
//! split with `shlex`, no shell in between.

use serde_json::Value;

/// Commands that only read. `find` and `rg` are here with the flags that
/// make them run or write something refused below; `awk`, `sed`, `xargs`
/// and `env` are not, because they can run other programs (finding B11).
const READ_ONLY_BINS: &[&str] = &[
    "ls", "cat", "head", "tail", "wc", "grep", "rg", "find", "pwd", "whoami", "id", "uname",
    "which", "stat", "du", "df", "realpath", "basename", "dirname", "diff",
];

// `git status`, `git log` and `git diff` are not here. Git reads the
// repository's own config, and that config can run programs
// (`core.fsmonitor` on status, `diff.external` and textconv on diff and log).
// An agent that can write files can write that config, so these still ask
// once. "Allow for this conversation" can remember them.

/// `find` flags that run a program, delete or write files.
const FIND_ACTION_FLAGS: &[&str] = &[
    "-exec", "-execdir", "-ok", "-okdir", "-delete", "-fprint", "-fprint0", "-fprintf", "-fls",
];

/// Commands that are never auto-allowed and never remembered.
const DENY_BINS: &[&str] = &[
    // Interpreters and shells: any of them runs any code.
    "python",
    "python3",
    "node",
    "deno",
    "bun",
    "bash",
    "sh",
    "zsh",
    "fish",
    "dash",
    "powershell",
    "pwsh",
    "cmd",
    "ruby",
    "perl",
    "php",
    "lua",
    "osascript",
    // Programs that run other programs.
    "env",
    "xargs",
    "nohup",
    "timeout",
    "nice",
    "exec",
    "eval",
    "watch",
    "awk",
    "gawk",
    "mawk",
    "sed",
    "busybox",
    // Privileges, accounts and permissions.
    "sudo",
    "su",
    "doas",
    "pkexec",
    "runas",
    "chmod",
    "chown",
    "chgrp",
    "passwd",
    "useradd",
    "userdel",
    "usermod",
    "visudo",
    "crontab",
    "setfacl",
    "icacls",
    "takeown",
    // Deleting data and the machine itself.
    "rm",
    "rmdir",
    "del",
    "shred",
    "dd",
    "mkfs",
    "fdisk",
    "mount",
    "umount",
    "shutdown",
    "reboot",
    "poweroff",
    "halt",
    "kill",
    "killall",
    "pkill",
    // The network.
    "curl",
    "wget",
    "ssh",
    "scp",
    "sftp",
    "rsync",
    "nc",
    "ncat",
    "netcat",
    "socat",
    "telnet",
    "ftp",
];

/// Commands with subcommands: a grant without the subcommand would cover
/// all of them (`git` would allow `git push`), so it is never stored.
const MULTI_COMMAND_BINS: &[&str] = &[
    "git",
    "gh",
    "cargo",
    "npm",
    "npx",
    "pnpm",
    "yarn",
    "docker",
    "podman",
    "kubectl",
    "systemctl",
    "pip",
    "pip3",
    "uv",
    "go",
    "rustup",
    "brew",
    "apt",
    "apt-get",
    "winget",
];

/// Path fragments that hold secrets. A command naming one always asks.
const SENSITIVE_FRAGMENTS: &[&str] = &[
    ".env",
    ".ssh",
    "id_rsa",
    "id_ed25519",
    ".aws",
    ".netrc",
    ".git-credentials",
    ".gnupg",
    "secrets",
    "secret",
    "credential",
    "config.toml",
    "vault",
    "token",
    "shadow",
    ".pem",
    ".key",
    "/proc/",
];

fn is_shell_tool(tool_name: &str) -> bool {
    matches!(tool_name, "shell_exec" | "process_start")
}

/// The command a shell tool call would run, as argv. `None` when the call
/// is not a shell tool or the command cannot be read safely.
fn argv_of(tool_name: &str, input: &Value) -> Option<Vec<String>> {
    let command = input["command"].as_str()?.trim();
    if command.is_empty() {
        return None;
    }
    match tool_name {
        "shell_exec" => {
            if crate::subprocess_sandbox::contains_shell_metacharacters(command).is_some() {
                return None;
            }
            let argv = shlex::split(command)?;
            (!argv.is_empty()).then_some(argv)
        }
        "process_start" => {
            let mut argv = vec![command.to_string()];
            if let Some(args) = input["args"].as_array() {
                for a in args {
                    argv.push(a.as_str()?.to_string());
                }
            }
            Some(argv)
        }
        _ => None,
    }
}

/// The program name without its path or `.exe`, lower case.
fn base_name(program: &str) -> String {
    let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
    let lower = name.to_ascii_lowercase();
    lower.strip_suffix(".exe").unwrap_or(&lower).to_string()
}

fn names_a_secret(argv: &[String]) -> bool {
    argv.iter().any(|a| {
        let a = a.to_ascii_lowercase();
        SENSITIVE_FRAGMENTS.iter().any(|f| a.contains(f))
    })
}

/// Whether the program is named with a path (`./ls`, `/usr/bin/ls`).
/// An agent that can write files can put its own program at such a path
/// and give it a read-only name, so only a bare name found on `PATH`
/// counts as that program.
fn has_path(program: &str) -> bool {
    program.contains(['/', '\\'])
}

/// A search that walks whole directory trees, or one that also reads hidden
/// and ignored files. Run over a home directory it reads every key file in
/// it, so it asks.
fn searches_widely(base: &str, args: &[String]) -> bool {
    let short_flag_has = |a: &str, flags: &[char]| {
        a.starts_with('-') && !a.starts_with("--") && a[1..].contains(flags)
    };
    match base {
        "grep" => args.iter().any(|a| {
            a == "--recursive"
                || a == "--dereference-recursive"
                || a.contains("recurse")
                || short_flag_has(a, &['r', 'R'])
        }),
        "rg" => args.iter().any(|a| {
            a == "--hidden"
                || a.starts_with("--no-ignore")
                || a == "--unrestricted"
                || short_flag_has(a, &['u', '.'])
        }),
        _ => false,
    }
}

fn runs_or_writes(base: &str, args: &[String]) -> bool {
    match base {
        "find" => args.iter().any(|a| FIND_ACTION_FLAGS.contains(&a.as_str())),
        // `rg --pre cmd` runs `cmd` on every file.
        "rg" => args.iter().any(|a| a.starts_with("--pre")),
        // `git diff --output=f` and `git log --output f` write a file.
        "git" => args.iter().any(|a| a.starts_with("--output") || a == "-c"),
        _ => false,
    }
}

/// Whether this call is on the deny list: it always asks, and no grant or
/// read-only rule can change that.
pub fn is_denied(tool_name: &str, input: &Value) -> bool {
    if crate::tool_runner::ALWAYS_ASK_TOOLS.contains(&tool_name) {
        return true;
    }
    if !is_shell_tool(tool_name) {
        return false;
    }
    let Some(argv) = argv_of(tool_name, input) else {
        // Unreadable or metacharacters: ask every time.
        return true;
    };
    let base = base_name(&argv[0]);
    DENY_BINS.contains(&base.as_str()) || names_a_secret(&argv) || runs_or_writes(&base, &argv[1..])
}

/// Whether this `shell_exec` call only reads and may run without asking.
pub fn is_read_only(tool_name: &str, input: &Value) -> bool {
    if tool_name != "shell_exec" || is_denied(tool_name, input) {
        return false;
    }
    let Some(argv) = argv_of(tool_name, input) else {
        return false;
    };
    if has_path(&argv[0]) {
        return false;
    }
    let base = base_name(&argv[0]);
    READ_ONLY_BINS.contains(&base.as_str()) && !searches_widely(&base, &argv[1..])
}

/// Tools whose effect cannot be undone: a message sent, a mail sent, a file
/// deleted, a push, an agent killed. Each call can still be approved, but
/// "Allow for this conversation" is never offered or stored for them, so the
/// owner sees every one first. Without this, one allowance on `channel_send`
/// would let the agent message anyone with anything for the rest of the
/// conversation.
pub const NEVER_REMEMBER_TOOLS: &[&str] = &[
    "channel_send",
    "email_send",
    "file_delete",
    "git_push",
    "agent_kill",
];

/// What "Allow for this conversation" stores for this call, or `None` when
/// it may never be remembered.
///
/// - Deny list and [`NEVER_REMEMBER_TOOLS`]: `None`.
/// - Shell tools: the program name, plus its subcommand when the next word
///   is a plain word (`git log`, `cargo test`, `ls src`). A program with
///   subcommands and no plain subcommand (`git -C x log`) gives `None`.
/// - Any other tool: `""`, the whole tool for this agent in this conversation.
pub fn remember_prefix(tool_name: &str, input: &Value) -> Option<String> {
    if is_denied(tool_name, input) || NEVER_REMEMBER_TOOLS.contains(&tool_name) {
        return None;
    }
    if !is_shell_tool(tool_name) {
        return Some(String::new());
    }
    let argv = argv_of(tool_name, input)?;
    let base = base_name(&argv[0]);
    // A program named with a path is remembered with that path, so a grant
    // for `git log` does not cover `./git log`, a program the agent wrote.
    let program = if has_path(&argv[0]) {
        argv[0].clone()
    } else {
        base.clone()
    };
    let sub = argv.get(1).filter(|w| {
        let mut chars = w.chars();
        chars.next().is_some_and(|c| c.is_ascii_lowercase())
            && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
    });
    match sub {
        Some(sub) => Some(format!("{program} {sub}")),
        None if MULTI_COMMAND_BINS.contains(&base.as_str()) => None,
        None => Some(program),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sh(cmd: &str) -> Value {
        json!({ "command": cmd })
    }

    #[test]
    fn plain_reads_are_read_only() {
        for cmd in [
            "ls -la",
            "cat README.md",
            "head -n 5 src/main.rs",
            "grep -n \"fn main\" src/main.rs",
            "rg approval crates",
            "find . -name Cargo.toml",
        ] {
            assert!(is_read_only("shell_exec", &sh(cmd)), "{cmd}");
        }
    }

    #[test]
    fn reads_that_run_or_write_are_not_read_only() {
        for cmd in [
            "find . -exec rm {} ;",
            "find . -name x -delete",
            "find / -fprintf out %p",
            "awk 'BEGIN{system(\"id\")}'",
            "sed -i s/a/b/ file",
            "rg --pre ./evil x",
            "git push",
            "git status",
            "git log --oneline -5",
            "git -c core.pager=sh log",
            "git diff --output=out.txt",
            "ls | sh",
            "cat a > b",
            "cat $(whoami)",
            "env ls",
            "xargs ls",
            "./ls",
            "/usr/bin/ls",
            "grep -rn key /home",
            "grep -R key /home",
            "grep --recursive key /home",
            "grep -d recurse key /home",
            "rg --hidden key /home",
            "rg -uu key /home",
            "rg --no-ignore key /home",
        ] {
            assert!(!is_read_only("shell_exec", &sh(cmd)), "{cmd}");
        }
    }

    #[test]
    fn reading_a_secret_always_asks() {
        for cmd in [
            "cat .env",
            "cat ~/.ssh/id_rsa",
            "grep key ~/.freeco-ai/config.toml",
            "cat /proc/self/environ",
            "ls secrets",
        ] {
            assert!(is_denied("shell_exec", &sh(cmd)), "{cmd}");
            assert!(!is_read_only("shell_exec", &sh(cmd)), "{cmd}");
            assert_eq!(remember_prefix("shell_exec", &sh(cmd)), None, "{cmd}");
        }
    }

    #[test]
    fn deny_list_is_never_remembered() {
        for cmd in [
            "rm -rf build",
            "sudo ls",
            "python3 x.py",
            "curl https://example.com",
            "bash -c ls",
            "chmod 777 f",
        ] {
            assert_eq!(remember_prefix("shell_exec", &sh(cmd)), None, "{cmd}");
        }
        assert_eq!(
            remember_prefix("skill_install_github", &json!({"source": "o/r"})),
            None
        );
    }

    #[test]
    fn prefix_is_program_and_subcommand() {
        assert_eq!(
            remember_prefix("shell_exec", &sh("git log --oneline")).as_deref(),
            Some("git log")
        );
        assert_eq!(
            remember_prefix("shell_exec", &sh("cargo test -p freeco-memory")).as_deref(),
            Some("cargo test")
        );
        assert_eq!(
            remember_prefix("shell_exec", &sh("/usr/bin/podman ps")).as_deref(),
            Some("/usr/bin/podman ps")
        );
        assert_eq!(
            remember_prefix("shell_exec", &sh("./git log")).as_deref(),
            Some("./git log")
        );
        assert_eq!(
            remember_prefix("shell_exec", &sh("ls -la")).as_deref(),
            Some("ls")
        );
        assert_eq!(remember_prefix("shell_exec", &sh("git -C /x push")), None);
        assert_eq!(
            remember_prefix(
                "process_start",
                &json!({"command": "podman", "args": ["logs", "freeco-daemon"]})
            )
            .as_deref(),
            Some("podman logs")
        );
    }

    #[test]
    fn irreversible_tools_are_never_remembered() {
        let send = json!({"channel": "telegram", "recipient": "x", "message": "hi"});
        assert_eq!(remember_prefix("channel_send", &send), None);
        for tool in NEVER_REMEMBER_TOOLS {
            assert_eq!(remember_prefix(tool, &json!({})), None, "{tool}");
        }
    }

    #[test]
    fn other_tools_are_remembered_whole() {
        assert_eq!(
            remember_prefix("browser_run_js", &json!({"expression": "1"})).as_deref(),
            Some("")
        );
        assert!(!is_read_only("browser_run_js", &json!({"expression": "1"})));
    }
}

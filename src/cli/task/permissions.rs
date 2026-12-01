use crate::agent_loop::WorkspaceAction;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};

trait ReadWrite: Read + Write {}

impl<T: Read + Write> ReadWrite for T {}

pub(super) struct OfflinePermissionPrompter {
    terminal: Option<File>,
}

impl OfflinePermissionPrompter {
    pub(super) fn new(enabled: bool) -> Self {
        let terminal = if enabled {
            OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/tty")
                .ok()
        } else {
            None
        };
        Self { terminal }
    }

    pub(super) fn confirm(&mut self, action: &WorkspaceAction) -> io::Result<bool> {
        confirm_offline_profile_action_with_terminal(
            self.terminal
                .as_mut()
                .map(|terminal| terminal as &mut dyn ReadWrite),
            action,
        )
    }
}

fn confirm_full_access_with_terminal(terminal: Option<&mut dyn ReadWrite>) -> io::Result<bool> {
    let Some(terminal) = terminal else {
        return Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "no controlling terminal is available",
        ));
    };
    writeln!(
        terminal,
        "Full Access can run direct-argv programs as your current OS user, read and change files you can access, inherit your environment, and use your network. Process output may be sent to the selected AI provider as part of the next request. Krypper applies no process sandbox, workspace boundary, or network egress restriction. Your outer OS/container rules still apply; this does not grant root."
    )?;
    write!(
        terminal,
        "Confirm Full Access for this task only? Type yes to continue: "
    )?;
    terminal.flush()?;
    let mut answer = Vec::with_capacity(4);
    let mut byte = [0_u8; 1];
    while answer.len() < 16 {
        match terminal.read(&mut byte)? {
            0 => break,
            _ if byte[0] == b'\n' => break,
            _ if byte[0] == b'\r' => continue,
            _ => answer.push(byte[0]),
        }
    }
    Ok(answer.eq_ignore_ascii_case(b"yes"))
}

pub(super) fn confirm_full_access_for_task() -> io::Result<bool> {
    let mut terminal = OpenOptions::new().read(true).write(true).open("/dev/tty")?;
    confirm_full_access_with_terminal(Some(&mut terminal))
}

fn confirm_offline_profile_action_with_terminal(
    terminal: Option<&mut dyn ReadWrite>,
    action: &WorkspaceAction,
) -> io::Result<bool> {
    let Some(terminal) = terminal else {
        return Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "no controlling terminal is available",
        ));
    };
    match action {
        WorkspaceAction::OfflineReadOnlyExec { request } => {
            use crate::tools::process::SandboxExecutable;
            let executable = match request.executable() {
                SandboxExecutable::Cargo => "cargo",
                SandboxExecutable::Rustc => "rustc",
            };
            if let Some(destination) = request.managed_connect() {
                writeln!(
                    terminal,
                    "Approve one sandboxed process action with this exact managed TCP destination?"
                )?;
                writeln!(
                    terminal,
                    "Only HTTP CONNECT to {}:{} is routed; direct egress and every other destination are denied.",
                    destination.hostname(),
                    destination.port()
                )?;
            } else if request.network() == krypper_sandbox::NetworkRequirement::IsolatedLoopback {
                writeln!(
                    terminal,
                    "Approve one sandboxed process action with isolated IPv4/IPv6 loopback only?"
                )?;
                writeln!(
                    terminal,
                    "External network access is unavailable; the host loopback is isolated."
                )?;
            } else {
                writeln!(terminal, "Approve one sandboxed offline process action?")?;
            }
            writeln!(terminal, "Executable: {executable}")?;
            writeln!(terminal, "Arguments (passed directly, one item per line):")?;
            for (index, argument) in request.arguments().iter().enumerate() {
                writeln!(
                    terminal,
                    "  [{index}] \"{}\"",
                    escape_terminal_argument(argument)
                )?;
            }
            writeln!(
                terminal,
                "Workspace-relative working directory: \"{}\"",
                escape_terminal_argument(request.working_directory())
            )?;
        }
        WorkspaceAction::OfflineCargoTest { test_filter } => {
            writeln!(
                terminal,
                "Approve one fixed sandboxed offline Cargo test action?"
            )?;
            match test_filter {
                Some(filter) => writeln!(
                    terminal,
                    "Exact test filter: \"{}\"",
                    escape_terminal_argument(filter)
                )?,
                None => writeln!(terminal, "Exact test filter: none")?,
            }
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "action is not an offline process profile request",
            ));
        }
    }
    write!(terminal, "Type yes to approve this action only: ")?;
    terminal.flush()?;
    let mut answer = Vec::with_capacity(4);
    let mut byte = [0_u8; 1];
    while answer.len() < 16 {
        match terminal.read(&mut byte)? {
            0 => break,
            _ if byte[0] == b'\n' => break,
            _ if byte[0] == b'\r' => continue,
            _ => answer.push(byte[0]),
        }
    }
    Ok(answer.eq_ignore_ascii_case(b"yes"))
}

fn escape_terminal_argument(value: &str) -> String {
    value.escape_debug().to_string()
}

#[cfg(test)]
mod full_access_confirmation_tests {
    use super::confirm_full_access_with_terminal;
    use std::io::{self, Cursor, Read, Write};

    struct ScriptedTerminal {
        input: Cursor<Vec<u8>>,
        output: Vec<u8>,
    }

    impl Read for ScriptedTerminal {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.input.read(buffer)
        }
    }

    impl Write for ScriptedTerminal {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            self.output.extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn unavailable_terminal_fails_closed_and_decline_is_not_authorization() {
        assert!(confirm_full_access_with_terminal(None).is_err());

        let mut terminal = ScriptedTerminal {
            input: Cursor::new(b"no\n".to_vec()),
            output: Vec::new(),
        };
        assert!(!confirm_full_access_with_terminal(Some(&mut terminal)).unwrap());
        assert!(String::from_utf8_lossy(&terminal.output).contains("no process sandbox"));
    }

    #[test]
    fn exact_yes_confirms_only_after_the_full_risk_text_is_written() {
        let mut terminal = ScriptedTerminal {
            input: Cursor::new(b"yes\n".to_vec()),
            output: Vec::new(),
        };
        assert!(confirm_full_access_with_terminal(Some(&mut terminal)).unwrap());
        let warning = String::from_utf8_lossy(&terminal.output);
        assert!(warning.contains("network egress restriction"));
        assert!(warning.contains("may be sent to the selected AI provider"));
    }
}

#[cfg(test)]
mod offline_profile_prompt_tests {
    use super::confirm_offline_profile_action_with_terminal;
    use crate::agent_loop::WorkspaceAction;
    use crate::tools::process::{OfflineReadOnlyExecRequest, SandboxExecutable};
    use std::io::{self, Cursor, Read, Write};

    struct ScriptedTerminal {
        input: Cursor<Vec<u8>>,
        output: Vec<u8>,
    }

    impl Read for ScriptedTerminal {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.input.read(buffer)
        }
    }

    impl Write for ScriptedTerminal {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            self.output.extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn direct_argv_prompt_shows_each_escaped_argument_and_requires_exact_yes() {
        let request = OfflineReadOnlyExecRequest::new(
            SandboxExecutable::Cargo,
            vec!["test".to_owned(), "line\"quote\\slash".to_owned()],
            "crates/example",
        )
        .expect("valid direct-argv fixture");
        let action = WorkspaceAction::OfflineReadOnlyExec { request };
        let mut terminal = ScriptedTerminal {
            input: Cursor::new(b"yes\n".to_vec()),
            output: Vec::new(),
        };

        assert!(
            confirm_offline_profile_action_with_terminal(Some(&mut terminal), &action).unwrap()
        );
        let prompt = String::from_utf8(terminal.output).unwrap();
        assert!(prompt.contains("Executable: cargo"));
        assert!(prompt.contains("[0] \"test\""));
        assert!(prompt.contains(r#"line\"quote\\slash"#));
        assert!(prompt.contains("Workspace-relative working directory: \"crates/example\""));
        assert!(!prompt.contains(r#"line"quote\slash"#));
    }

    #[test]
    fn isolated_loopback_prompt_names_scope_and_denies_external_network() {
        let request = OfflineReadOnlyExecRequest::new_isolated_loopback(
            SandboxExecutable::Cargo,
            vec!["check".to_owned()],
            ".",
        )
        .expect("valid isolated-loopback request");
        let action = WorkspaceAction::OfflineReadOnlyExec { request };
        let mut terminal = ScriptedTerminal {
            input: Cursor::new(b"yes\n".to_vec()),
            output: Vec::new(),
        };

        assert!(
            confirm_offline_profile_action_with_terminal(Some(&mut terminal), &action).unwrap()
        );
        let prompt = String::from_utf8(terminal.output).unwrap();
        assert!(prompt.contains("isolated IPv4/IPv6 loopback only"));
        assert!(prompt.contains("External network access is unavailable"));
        assert!(prompt.contains("host loopback is isolated"));
    }

    #[test]
    fn unavailable_terminal_and_decline_do_not_approve_an_action() {
        let action = WorkspaceAction::OfflineCargoTest {
            test_filter: Some("exact_case".to_owned()),
        };
        assert!(confirm_offline_profile_action_with_terminal(None, &action).is_err());
        let mut terminal = ScriptedTerminal {
            input: Cursor::new(b"no\n".to_vec()),
            output: Vec::new(),
        };
        assert!(
            !confirm_offline_profile_action_with_terminal(Some(&mut terminal), &action).unwrap()
        );
        assert!(String::from_utf8(terminal.output)
            .unwrap()
            .contains("Exact test filter: \"exact_case\""));
    }
}

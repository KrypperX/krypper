use crate::tools::{create_text_file, list_directory, read_text_file};
use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};

mod checkpoint_files;
mod config;
pub(crate) use self::config::{ModelDefaults, RoutingMode};
mod context;
mod credential_vault;
mod fallback_runtime;
mod help;
mod model_catalog;
mod model_evidence;
pub(crate) mod model_routing;
mod model_selection;
mod models;
mod outcome;
mod provider_profiles;
mod providers;
mod settings;
mod setup;
mod setup_probe;
mod task;
mod task_args;
mod task_history;
#[cfg(feature = "tui")]
mod tui_local_read;
#[cfg(feature = "tui")]
pub use self::tui_local_read::{
    run_tui_local_model_read_only, run_tui_local_read, run_tui_local_read_cancellable,
    LocalReadCancellation, LocalReadWorkspace,
};
mod task_routing_state;
use self::help::{
    contains_help_before_terminator, starts_with_option, unrecognized_arguments, usage_error,
    write_list_help, write_root_help, write_show_help, write_write_help,
};
#[cfg(test)]
use self::model_selection::prepare_model_source;
use self::task::run_task;
#[cfg(test)]
use self::task::{run_task_with_endpoint, snapshot_task_and_turn_state};

const MAX_FILE_SIZE: usize = 1024 * 1024;

/// Inspects one explicitly selected checkpoint in the current workspace.
///
/// This local host adapter reads a bounded regular file and returns only saved
/// identity and state. It neither loads an executable session nor resumes it.
#[cfg(feature = "tui")]
pub fn inspect_local_saved_task(
    path: &std::path::Path,
) -> io::Result<crate::frontend::FrontendSavedTask> {
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = path;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "saved checkpoint inspection is available only on Linux and macOS",
        ))
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use crate::frontend::{
            FrontendProtocol, FRONTEND_PROTOCOL_VERSION, TASK_SNAPSHOT_CAPABILITY,
        };
        let protocol = FrontendProtocol::negotiate(
            FRONTEND_PROTOCOL_VERSION,
            &[TASK_SNAPSHOT_CAPABILITY],
            &[],
        )
        .map_err(io::Error::other)?;
        let bytes = checkpoint_files::read_regular_task_checkpoint(path).map_err(|error| {
            io::Error::new(
                error.kind(),
                "could not read a bounded regular checkpoint file",
            )
        })?;
        protocol
            .inspect_saved_task(&bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }
}

/// Runs Rejentt using the process arguments and standard streams.
pub fn run() -> i32 {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if command_needs_user_settings(&args) {
        if let Err(error) = settings::migrate_previous_user_settings() {
            let _ = writeln!(
                io::stderr().lock(),
                "rejentt: cannot migrate user settings: {error}"
            );
            return 1;
        }
    }
    let stdin = io::stdin();
    let stdout = io::stdout();
    let stderr = io::stderr();
    match run_with(
        &args,
        &mut stdin.lock(),
        &mut stdout.lock(),
        &mut stderr.lock(),
    ) {
        Ok(code) => code,
        Err(error) => {
            let _ = writeln!(io::stderr().lock(), "rejentt: error: {error}");
            1
        }
    }
}

fn command_needs_user_settings(args: &[OsString]) -> bool {
    let Some(command) = args.first().and_then(|argument| argument.to_str()) else {
        return false;
    };
    matches!(command, "task" | "models" | "setup") && !contains_help_before_terminator(&args[1..])
}

fn run_with(
    args: &[OsString],
    input: &mut dyn Read,
    output: &mut dyn Write,
    error: &mut dyn Write,
) -> io::Result<i32> {
    let Some(command) = args.first() else {
        return usage_error(error, None, "a command is required");
    };
    let Some(command_name) = command.to_str() else {
        return usage_error(error, None, "invalid command");
    };

    if command_name == "-h" || command_name == "--help" {
        write_root_help(output)?;
        return Ok(0);
    }

    let arguments = &args[1..];
    if command_name == "--version" {
        if !arguments.is_empty() {
            return usage_error(error, None, &unrecognized_arguments(arguments, 0));
        }
        writeln!(output, "rejentt {}", env!("CARGO_PKG_VERSION"))?;
        return Ok(0);
    }

    match command_name {
        "show" => run_show(arguments, output, error),
        "list" => run_list(arguments, output, error),
        "write" => run_write(arguments, input, output, error),
        "task" => run_task(arguments, input, output, error),
        "task-history" => task_history::run(arguments, output, error),
        "models" => models::run(arguments, output, error),
        "providers" => providers::run(arguments, output, error),
        "context" => context::run(arguments, output, error),
        "setup" => setup::run(arguments, input, output, error),
        _ if command_name.starts_with('-') => usage_error(
            error,
            None,
            &format!("unrecognized arguments: {command_name}"),
        ),
        _ => usage_error(
            error,
            None,
            &format!(
                "invalid choice: '{command_name}' (choose from 'show', 'list', 'write', 'task', 'task-history', 'models', 'providers', 'context', 'setup')"
            ),
        ),
    }
}

fn run_show(
    arguments: &[OsString],
    output: &mut dyn Write,
    error: &mut dyn Write,
) -> io::Result<i32> {
    if contains_help_before_terminator(arguments) {
        write_show_help(output)?;
        return Ok(0);
    }
    let mut positional = arguments;
    let options_ended = positional.first().is_some_and(|argument| argument == "--");
    if options_ended {
        positional = &positional[1..];
    }
    let Some(path) = positional.first() else {
        return usage_error(
            error,
            Some("show"),
            "the following arguments are required: path",
        );
    };
    if (!options_ended && starts_with_option(path)) || positional.len() > 1 {
        let unrecognized = if !options_ended && starts_with_option(path) {
            unrecognized_arguments(positional, 0)
        } else {
            unrecognized_arguments(positional, 1)
        };
        return usage_error(error, Some("show"), &unrecognized);
    }
    match read_text_file(path.as_os_str()) {
        Ok(contents) => {
            output.write_all(contents.as_bytes())?;
            Ok(0)
        }
        Err(cause) => usage_error(error, Some("show"), cause.message()),
    }
}

fn run_list(
    arguments: &[OsString],
    output: &mut dyn Write,
    error: &mut dyn Write,
) -> io::Result<i32> {
    if contains_help_before_terminator(arguments) {
        write_list_help(output)?;
        return Ok(0);
    }
    let mut positional = arguments;
    if positional.first().is_some_and(|argument| argument == "--") {
        positional = &positional[1..];
    } else if positional
        .first()
        .is_some_and(|argument| starts_with_option(argument))
    {
        return usage_error(error, Some("list"), &unrecognized_arguments(positional, 0));
    }
    if positional.len() > 1 {
        return usage_error(error, Some("list"), &unrecognized_arguments(positional, 1));
    }
    let path = positional
        .first()
        .map_or_else(|| OsStr::new("."), OsString::as_os_str);
    match list_directory(path) {
        Ok(entries) => {
            for line in entries {
                writeln!(output, "{line}")?;
            }
            Ok(0)
        }
        Err(cause) => usage_error(error, Some("list"), cause.message()),
    }
}

fn run_write(
    arguments: &[OsString],
    input: &mut dyn Read,
    output: &mut dyn Write,
    error: &mut dyn Write,
) -> io::Result<i32> {
    let mut position = 0;
    let mut from_stdin = false;
    let mut options_ended = false;
    while let Some(argument) = arguments.get(position) {
        if !options_ended {
            if argument == "-h" || argument == "--help" {
                write_write_help(output)?;
                return Ok(0);
            }
            if argument == "--stdin" {
                from_stdin = true;
                position += 1;
                continue;
            }
            if argument == "--" {
                options_ended = true;
                position += 1;
                continue;
            }
            if starts_with_option(argument) {
                return usage_error(
                    error,
                    Some("write"),
                    &unrecognized_arguments(arguments, position),
                );
            }
        }
        break;
    }

    let Some(path) = arguments.get(position) else {
        return usage_error(
            error,
            Some("write"),
            "the following arguments are required: path",
        );
    };
    position += 1;
    let trailing = &arguments[position..];

    let text = if from_stdin {
        if !trailing.is_empty() {
            return usage_error(
                error,
                Some("write"),
                "extra text is not allowed with --stdin",
            );
        }
        let mut bytes = Vec::with_capacity(MAX_FILE_SIZE + 1);
        input
            .take(MAX_FILE_SIZE as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_FILE_SIZE {
            return usage_error(error, Some("write"), "stdin exceeds 1 MiB");
        }
        match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(_) => return usage_error(error, Some("write"), "stdin is not valid UTF-8"),
        }
    } else {
        if trailing.is_empty() {
            return usage_error(error, Some("write"), "text is required");
        }
        let mut words = Vec::with_capacity(trailing.len());
        for word in trailing {
            let Some(word) = word.to_str() else {
                return usage_error(error, Some("write"), "text is not valid UTF-8");
            };
            words.push(word);
        }
        words.join(" ")
    };

    match create_text_file(path.as_os_str(), &text) {
        Ok(()) => Ok(0),
        Err(cause) => usage_error(error, Some("write"), cause.message()),
    }
}

#[cfg(test)]
mod tests {
    use super::run_with;
    use std::ffi::OsString;
    use std::io::{Cursor, Read};

    struct CountingReader {
        input: Cursor<Vec<u8>>,
        bytes_read: usize,
    }

    impl Read for CountingReader {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let bytes_read = self.input.read(buffer)?;
            self.bytes_read += bytes_read;
            Ok(bytes_read)
        }
    }

    #[test]
    fn write_help_is_printed_to_stdout() {
        let args = [OsString::from("write"), OsString::from("--help")];
        let mut input = Cursor::new(Vec::<u8>::new());
        let mut output = Vec::new();
        let mut error = Vec::new();
        assert_eq!(
            run_with(&args, &mut input, &mut output, &mut error).unwrap(),
            0
        );
        assert!(String::from_utf8(output)
            .unwrap()
            .contains("usage: rejentt write"));
        assert!(error.is_empty());
    }

    #[test]
    fn oversized_task_line_stops_reading_without_buffering_the_rest() {
        const MAX_TASK_ACTION_LINE_BYTES: usize = 1024 * 1024 + 4096;

        let mut bytes = b"list . ".to_vec();
        bytes.extend(std::iter::repeat_n(b' ', MAX_TASK_ACTION_LINE_BYTES * 4));
        bytes.push(b'\n');
        let input_len = bytes.len();
        let mut input = CountingReader {
            input: Cursor::new(bytes),
            bytes_read: 0,
        };
        let args = [
            OsString::from("task"),
            OsString::from("--goal"),
            OsString::from("Inspect files"),
            OsString::from("--max-actions"),
            OsString::from("2"),
        ];
        let mut output = Vec::new();
        let mut error = Vec::new();

        let code = run_with(&args, &mut input, &mut output, &mut error).unwrap();

        assert_eq!(code, 1);
        assert!(input.bytes_read < input_len);
        assert!(String::from_utf8(output)
            .unwrap()
            .contains("action line exceeds limit of 1052672 bytes"));
    }
}

#[cfg(test)]
mod model_tests;

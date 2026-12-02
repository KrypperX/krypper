use super::super::errors::ModelError;
use super::super::limits::{MAX_READ_RANGE_LINES, MAX_SEARCH_QUERY_BYTES};
use super::super::tool_set::AdvertisedToolNames;
use super::{checked_arguments, path_argument, positive_integer, string_argument};
use crate::contracts::goal_turn::WorkspaceAction;
use crate::tools::MAX_PATCH_BYTES;
use serde_json::Value;

pub(crate) fn action_from_call(
    name: &str,
    arguments: &Value,
    advertised_tools: &AdvertisedToolNames,
) -> Result<WorkspaceAction, ModelError> {
    if !advertised_tools.contains(name) {
        return Err(ModelError::InvalidToolCall("tool was not advertised"));
    }

    match name {
        "offline_cargo_test" => {
            let arguments = checked_arguments(arguments, &["test_filter"], &[])?;
            let test_filter = arguments
                .get("test_filter")
                .map(|_| string_argument(arguments, "test_filter"))
                .transpose()?;
            crate::tools::process::validate_test_filter(test_filter)
                .map_err(ModelError::InvalidArguments)?;
            Ok(WorkspaceAction::OfflineCargoTest {
                test_filter: test_filter.map(str::to_owned),
            })
        }
        "offline_read_only_exec"
        | "isolated_loopback_read_only_exec"
        | "managed_connect_read_only_exec" => {
            let (required, optional): (&[&str], &[&str]) =
                if name == "managed_connect_read_only_exec" {
                    (
                        &[
                            "executable",
                            "argv",
                            "working_directory",
                            "hostname",
                            "port",
                        ],
                        &[],
                    )
                } else {
                    (&["executable", "argv", "working_directory"], &[])
                };
            let arguments = checked_arguments(arguments, required, optional)?;
            let executable = match string_argument(arguments, "executable")? {
                "cargo" => crate::tools::process::SandboxExecutable::Cargo,
                "rustc" => crate::tools::process::SandboxExecutable::Rustc,
                _ => {
                    return Err(ModelError::InvalidArguments(
                        "executable must be cargo or rustc",
                    ));
                }
            };
            let argv = arguments
                .get("argv")
                .and_then(Value::as_array)
                .filter(|argv| {
                    !argv.is_empty()
                        && argv.len()
                            <= krypper_sandbox::runner_contract::MAX_READ_ONLY_EXEC_ARGUMENTS
                })
                .ok_or(ModelError::InvalidArguments(
                    "argv must contain 1 to 32 strings",
                ))?;
            let mut argument_bytes = 0_usize;
            let mut checked_argv = Vec::with_capacity(argv.len());
            for argument in argv {
                let argument = argument
                    .as_str()
                    .filter(|argument| {
                        !argument.is_empty()
                            && argument.len()
                                <= krypper_sandbox::runner_contract::MAX_READ_ONLY_EXEC_ARGUMENT_BYTES
                            && !argument.chars().any(char::is_control)
                    })
                    .ok_or(ModelError::InvalidArguments(
                        "argv items must be nonempty bounded strings without control characters",
                    ))?;
                argument_bytes = argument_bytes
                    .checked_add(argument.len())
                    .filter(|bytes| {
                        *bytes
                            <= krypper_sandbox::runner_contract::MAX_READ_ONLY_EXEC_ARGUMENT_TOTAL_BYTES
                    })
                    .ok_or(ModelError::InvalidArguments(
                        "argv exceeds the total byte limit",
                    ))?;
                checked_argv.push(argument.to_owned());
            }
            let working_directory = string_argument(arguments, "working_directory")?;
            let request = if name == "managed_connect_read_only_exec" {
                let port = arguments
                    .get("port")
                    .and_then(Value::as_u64)
                    .and_then(|port| u16::try_from(port).ok())
                    .filter(|port| *port > 0)
                    .ok_or(ModelError::InvalidArguments(
                        "port must be an integer between 1 and 65535",
                    ))?;
                crate::tools::process::OfflineReadOnlyExecRequest::new_managed_connect(
                    executable,
                    checked_argv,
                    working_directory,
                    string_argument(arguments, "hostname")?,
                    port,
                )
            } else if name == "isolated_loopback_read_only_exec" {
                crate::tools::process::OfflineReadOnlyExecRequest::new_isolated_loopback(
                    executable,
                    checked_argv,
                    working_directory,
                )
            } else {
                crate::tools::process::OfflineReadOnlyExecRequest::new(
                    executable,
                    checked_argv,
                    working_directory,
                )
            }
            .map_err(|_| {
                ModelError::InvalidArguments(
                    "working_directory or direct argv is outside the fixed read-only profile",
                )
            })?;
            Ok(WorkspaceAction::OfflineReadOnlyExec { request })
        }
        "full_access_host_process" => {
            let arguments = checked_arguments(
                arguments,
                &["executable", "argv", "working_directory"],
                &["executable", "argv", "working_directory"],
            )?;
            let executable = string_argument(arguments, "executable")?.to_owned();
            let argv = arguments
                .get("argv")
                .and_then(Value::as_array)
                .filter(|argv| argv.len() <= crate::tools::process::MAX_HOST_EXEC_ARGUMENTS)
                .ok_or(ModelError::InvalidArguments(
                    "argv must contain at most 32 strings",
                ))?;
            let mut checked_argv = Vec::with_capacity(argv.len());
            for argument in argv {
                let argument = argument
                    .as_str()
                    .filter(|argument| {
                        argument.len() <= crate::tools::process::MAX_HOST_EXEC_ARGUMENT_BYTES
                            && !argument.chars().any(char::is_control)
                    })
                    .ok_or(ModelError::InvalidArguments(
                        "argv items must be bounded strings without control characters",
                    ))?;
                checked_argv.push(argument.to_owned());
            }
            let working_directory = string_argument(arguments, "working_directory")?.to_owned();
            let request = crate::tools::process::HostProcessRequest::new(
                executable,
                checked_argv,
                working_directory,
            )
            .map_err(ModelError::InvalidArguments)?;
            Ok(WorkspaceAction::FullAccessHostProcess { request })
        }
        "read_file" => {
            let arguments = checked_arguments(arguments, &["path"], &["path"])?;
            Ok(WorkspaceAction::ReadFile {
                path: path_argument(arguments, "path")?,
            })
        }
        "read_range" => {
            let arguments = checked_arguments(
                arguments,
                &["path", "start_line", "max_lines"],
                &["path", "start_line", "max_lines"],
            )?;
            let start_line = positive_integer(arguments, "start_line")?;
            let max_lines = positive_integer(arguments, "max_lines")?;
            if max_lines > MAX_READ_RANGE_LINES {
                return Err(ModelError::InvalidArguments(
                    "max_lines must not exceed 200",
                ));
            }
            Ok(WorkspaceAction::ReadRange {
                path: path_argument(arguments, "path")?,
                start_line,
                max_lines,
            })
        }
        "list_directory" => {
            let arguments = checked_arguments(arguments, &["path"], &["path"])?;
            Ok(WorkspaceAction::ListDirectory {
                path: path_argument(arguments, "path")?,
            })
        }
        "create_directory" => {
            let arguments = checked_arguments(arguments, &["path"], &["path"])?;
            Ok(WorkspaceAction::CreateDirectory {
                path: path_argument(arguments, "path")?,
            })
        }
        "search_text" | "search_tree_text" => {
            let arguments =
                checked_arguments(arguments, &["directory", "query"], &["directory", "query"])?;
            let directory = path_argument(arguments, "directory")?;
            let query = string_argument(arguments, "query")?;
            if query.is_empty() || query.len() > MAX_SEARCH_QUERY_BYTES {
                return Err(ModelError::InvalidArguments(
                    "query must be nonempty and at most 4 KiB",
                ));
            }
            if name == "search_text" {
                Ok(WorkspaceAction::SearchText {
                    directory,
                    query: query.to_owned(),
                })
            } else {
                Ok(WorkspaceAction::SearchTreeText {
                    directory,
                    query: query.to_owned(),
                })
            }
        }
        "create_file" => {
            let arguments =
                checked_arguments(arguments, &["path", "contents"], &["path", "contents"])?;
            Ok(WorkspaceAction::CreateFile {
                path: path_argument(arguments, "path")?,
                contents: string_argument(arguments, "contents")?.to_owned(),
            })
        }
        "replace_text" => {
            let arguments = checked_arguments(
                arguments,
                &["path", "match_text", "replacement_text"],
                &["path", "match_text", "replacement_text"],
            )?;
            let match_text = string_argument(arguments, "match_text")?;
            if match_text.is_empty() {
                return Err(ModelError::InvalidArguments("match_text must not be empty"));
            }
            Ok(WorkspaceAction::ReplaceText {
                path: path_argument(arguments, "path")?,
                match_text: match_text.to_owned(),
                replacement_text: string_argument(arguments, "replacement_text")?.to_owned(),
            })
        }
        "apply_patch" => {
            let arguments = checked_arguments(arguments, &["path", "patch"], &["path", "patch"])?;
            let patch = string_argument(arguments, "patch")?;
            if patch.is_empty() || patch.len() > MAX_PATCH_BYTES {
                return Err(ModelError::InvalidArguments(
                    "patch must be nonempty and at most 32 KiB",
                ));
            }
            Ok(WorkspaceAction::ApplyPatch {
                path: path_argument(arguments, "path")?,
                patch: patch.to_owned(),
            })
        }
        "complete_task" => {
            let arguments = checked_arguments(arguments, &["result"], &["result"])?;
            let result = string_argument(arguments, "result")?;
            if result.trim().is_empty() {
                return Err(ModelError::InvalidArguments("result must not be empty"));
            }
            Ok(WorkspaceAction::Complete {
                result: result.to_owned(),
            })
        }
        _ => Err(ModelError::UnsupportedTool {
            name: name.to_owned(),
            arguments: arguments.clone(),
        }),
    }
}

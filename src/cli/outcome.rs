use crate::task_lifecycle::TurnOutcome;
use std::io::{self, Write};

mod observation;

#[cfg(test)]
pub(super) use observation::quoted_path_token;
pub(super) use observation::write_observation;

pub(super) fn write_turn_outcome(
    output: &mut dyn Write,
    prefix: &str,
    outcome: Option<&TurnOutcome>,
) -> io::Result<()> {
    match outcome {
        Some(TurnOutcome::Success { result }) => writeln!(output, "{prefix}success: {result}"),
        Some(TurnOutcome::Failure { detail }) => writeln!(output, "{prefix}failure: {detail}"),
        None => writeln!(output, "{prefix}cancelled by caller"),
    }
}

#[cfg(test)]
mod tests {
    use super::{write_observation, write_turn_outcome};
    use crate::agent_loop::WorkspaceObservation;
    use crate::task_lifecycle::TurnOutcome;
    use std::io::{self, Write};
    use std::path::PathBuf;

    #[test]
    fn turn_outcome_variants_keep_the_existing_text_and_newline() {
        let cases = [
            (
                Some(TurnOutcome::Success {
                    result: "finished".to_owned(),
                }),
                "prefixsuccess: finished\n",
            ),
            (
                Some(TurnOutcome::Failure {
                    detail: "could not finish".to_owned(),
                }),
                "prefixfailure: could not finish\n",
            ),
            (None, "prefixcancelled by caller\n"),
        ];

        for (outcome, expected) in cases {
            let mut output = Vec::new();
            write_turn_outcome(&mut output, "prefix", outcome.as_ref()).unwrap();
            assert_eq!(String::from_utf8(output).unwrap(), expected);
        }
    }

    #[test]
    fn rendering_propagates_writer_errors() {
        struct BrokenWriter;

        impl Write for BrokenWriter {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "fixture"))
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut output = BrokenWriter;
        let error = write_turn_outcome(&mut output, "", None).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);

        let error = write_observation(
            &mut output,
            1,
            &WorkspaceObservation::FileCreated {
                path: PathBuf::from("created.txt"),
                bytes_written: 1,
            },
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }
}

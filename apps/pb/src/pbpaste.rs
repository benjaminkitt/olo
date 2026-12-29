//! `pbpaste`, as macOS's: the clipboard's text on its output (nothing,
//! if what's copied isn't text). The session puts it on PATH as
//! `pbpaste`. macOS's `-pboard` and `-Prefer` are taken and ignored.

use std::{io::Write, process::ExitCode};

/// Text's types, the best first (as Olo's apps copy it).
const TEXT: [&str; 5] = ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING", "STRING", "TEXT"];

fn main() -> ExitCode {
    olo_crash::install();
    let input = if std::env::args_os().skip(1).any(|a| a == "-help" || a == "--help") {
        Ok(Some(b"usage: pbpaste [-pboard {general | ruler | find | font}] [-Prefer {txt | rtf | ps}]\n  Writes the clipboard's text to its output.\n".to_vec()))
    } else {
        olo_kit_base::clipboard::read(&TEXT)
    };
    paste(input, std::io::stdout().lock(), std::io::stderr().lock())
}

fn paste(input: Result<Option<Vec<u8>>, String>, mut out: impl Write, mut err: impl Write) -> ExitCode {
    let error = match input {
        Ok(None) => return ExitCode::SUCCESS,
        Ok(Some(data)) => match out.write_all(&data).and_then(|()| out.flush()) {
            Ok(()) => return ExitCode::SUCCESS,
            // A reader such as `head` can finish before pbpaste does.
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => return ExitCode::SUCCESS,
            Err(e) => format!("/dev/stdout: {e}"),
        },
        Err(e) => e,
    };
    let _ = writeln!(err, "pbpaste: {error}");
    ExitCode::FAILURE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paste_reports_a_full_destination_and_accepts_a_closed_pipe() {
        let text = || Ok(Some(b"copied text".to_vec()));
        let full = || std::fs::File::options().write(true).open("/dev/full").unwrap();
        let mut error = Vec::new();
        for out in [Box::new(full()) as Box<dyn Write>, Box::new(std::io::BufWriter::new(full()))] {
            assert_eq!(paste(text(), out, &mut error), ExitCode::FAILURE);
            assert!(!error.is_empty());
            error.clear();
        }
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        assert_eq!(paste(text(), writer, &mut error), ExitCode::SUCCESS);
        assert!(error.is_empty());
    }
}

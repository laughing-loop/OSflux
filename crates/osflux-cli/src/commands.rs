//! What each subcommand does. Writing, planning and checking all go through
//! the engine Studio uses; this module only asks and prints.

use std::io::{IsTerminal, Read, Write};
use std::path::Path;

use clap::CommandFactory;
use osflux_engine::{
    assess_all_targets, create_write_intent, now_unix_seconds, record_write_authorization,
    verify_drive_against_image, AuditEvent, AuditEventKind, CancelToken, TargetAssessmentError,
    Verification, VerifyError, VerifyMethod, VerifyReport, WriteIntent, WriteIntentStatus,
    WritePreflightError,
};
use sha2::{Digest, Sha256};

use crate::cli::{Cli, Command, WriteArgs};
use crate::legacy::{
    self, format_rate, format_size, OutputFormat, RawWriteProgressPrinter, SetupChoices, Style,
    WriteChoices, EXIT_NOT_READY,
};

/// Runs a parsed command line and returns the exit code.
pub(crate) fn run(cli: Cli) -> i32 {
    if cli.version {
        legacy::print_version();
        return 0;
    }
    let quiet = cli.quiet;
    let Some(command) = cli.command else {
        let _ = Cli::command().print_help();
        return 2;
    };
    match command {
        Command::List { json } => list(json),
        Command::Write(args) => write(args, quiet),
        Command::Verify { image, drive, json } => verify(&image, drive, json, quiet),
        Command::Info { image, json } => {
            legacy::print_image_plan(&image, output_format(json));
            0
        }
        Command::Hash { file, json } => hash(&file, json),
        Command::Studio => studio(),
        Command::Completions { shell } => {
            clap_complete::generate(shell, &mut Cli::command(), "osflux", &mut std::io::stdout());
            0
        }
    }
}

fn output_format(json: bool) -> OutputFormat {
    if json {
        OutputFormat::Json
    } else {
        OutputFormat::Text
    }
}

fn list(json: bool) -> i32 {
    if !json {
        legacy::print_devices();
        return 0;
    }

    let drives: Vec<String> = assess_all_targets()
        .iter()
        .map(|assessment| indent(assessment.to_json_pretty().trim_end(), "  "))
        .collect();
    if drives.is_empty() {
        println!("[]");
    } else {
        println!("[\n{}\n]", drives.join(",\n"));
    }
    0
}

fn indent(text: &str, prefix: &str) -> String {
    text.lines()
        .map(|line| format!("{prefix}{line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Writes in one command: checks the drive, gets its confirmation (from
/// --confirm, or typed at a prompt), records it, then writes as
/// `--write --execute` does. The confirmation is always needed; nothing
/// stands in for it.
fn write(args: WriteArgs, quiet: bool) -> i32 {
    let WriteArgs {
        image,
        to,
        confirm,
        yes,
        no_verify,
        force_dismount,
        bypass_requirements,
        local_account,
        skip_privacy_questions,
        no_auto_bitlocker,
        copy_region,
        chunk_size,
    } = args;

    let mut setup = SetupChoices {
        copy_region,
        ..SetupChoices::default()
    };
    setup.options.bypass_requirements = bypass_requirements;
    setup.options.local_account = local_account.as_deref().map(legacy::parse_account_name);
    setup.options.skip_privacy_questions = skip_privacy_questions;
    setup.options.disable_bitlocker_auto_encryption = no_auto_bitlocker;

    let terminal = std::io::stdin().is_terminal();
    let audit = legacy::open_audit_log();
    let mut intent = match create_write_intent(&image, to) {
        Ok(intent) => intent,
        Err(error) => {
            legacy::record_audit_event(
                &audit,
                AuditEvent::new(AuditEventKind::WriteRefused, &image, to)
                    .with_detail(error.to_string()),
            );
            eprintln!("OSflux did not write the image.");
            match error {
                WritePreflightError::Target(TargetAssessmentError::NotFound { .. }) => {
                    eprintln!("There is no drive {to}.");
                    eprintln!(
                        "Run osflux list to see which number each drive has. Reading drives needs Administrator."
                    );
                }
                WritePreflightError::Image(error) => {
                    eprintln!("The image could not be read: {error}");
                    eprintln!("Check the path, or run osflux info on the image.");
                }
            }
            return 1;
        }
    };

    if intent.status != WriteIntentStatus::ConfirmationRequired {
        legacy::record_audit_event(
            &audit,
            AuditEvent::new(AuditEventKind::WriteRefused, &image, to).with_detail(&intent.reason),
        );
        eprintln!(
            "OSflux will not write to drive {to}: {}.",
            intent.preflight_reason
        );
        for warning in &intent.warnings {
            eprintln!("  - {warning}");
        }
        eprintln!(
            "Run osflux list to see which drives OSflux may write to. Drive numbers can change when drives are plugged in or unplugged."
        );
        return EXIT_NOT_READY;
    }

    let confirmation = match confirm {
        Some(confirmation) => confirmation,
        None if terminal => match ask_for_confirmation(&intent) {
            Some(confirmation) => confirmation,
            None => {
                legacy::record_audit_event(
                    &audit,
                    AuditEvent::for_intent(AuditEventKind::WriteCancelled, &intent),
                );
                eprintln!("Cancelled. Nothing was written.");
                return EXIT_NOT_READY;
            }
        },
        None => {
            eprintln!("OSflux did not write the image.");
            eprintln!(
                "Drive {to} needs its confirmation, and there is no terminal to ask in. Pass it with --confirm:"
            );
            eprintln!("  --confirm \"{}\"", phrase(&intent));
            if let Some(code) = &intent.short_confirmation {
                eprintln!("  or, because the drive is empty, --confirm {code}");
            }
            return 2;
        }
    };

    if !yes && !terminal {
        eprintln!("OSflux did not write the image.");
        eprintln!(
            "A final confirmation is needed, but there is no terminal to ask in. Pass --yes to confirm without a prompt."
        );
        eprintln!(
            "--yes only skips the final yes: --confirm with the drive's phrase or code is still needed."
        );
        return 2;
    }

    let authorizations = legacy::open_authorization_store();
    if let Err(error) =
        record_write_authorization(&mut intent, &image, &authorizations, now_unix_seconds())
    {
        eprintln!("OSflux could not record the confirmation.");
        eprintln!("{error}");
        return 1;
    }
    let mut event = AuditEvent::for_intent(AuditEventKind::Authorized, &intent);
    if intent.short_confirmation.is_some() {
        event =
            event.with_detail("the drive was empty, so its identity code may confirm the write");
    }
    legacy::record_audit_event(&audit, event);

    legacy::run_raw_write(
        &image,
        to,
        Some(&confirmation),
        chunk_size,
        WriteChoices {
            assume_yes: yes,
            verification: if no_verify {
                Verification::Skipped
            } else {
                Verification::ReadBack
            },
            setup,
            force_dismount,
            style: Style::Subcommands,
            quiet,
        },
        OutputFormat::Text,
    );
    0
}

fn phrase(intent: &WriteIntent) -> &str {
    intent.confirmation_phrase.as_deref().unwrap_or_default()
}

/// Shows what is about to be erased and reads the confirmation typed for
/// it. `None` when nothing was typed.
fn ask_for_confirmation(intent: &WriteIntent) -> Option<String> {
    eprintln!();
    eprintln!(
        "Drive {}: {} ({}), {}",
        intent.target_index,
        intent.target_model.as_deref().unwrap_or("unknown model"),
        intent
            .target_size_bytes
            .map(format_size)
            .unwrap_or_else(|| "size unknown".to_string()),
        intent.target_path
    );
    eprintln!("Image: {}", intent.image_source);
    if let Some(lost) = &intent.contents_acknowledgement {
        eprintln!("This will: {lost}. Everything on the drive is lost.");
    } else {
        eprintln!("Everything on the drive is erased.");
    }
    for warning in &intent.warnings {
        eprintln!("  warning: {warning}");
    }
    eprintln!();
    match &intent.short_confirmation {
        Some(code) => eprintln!(
            "To go on, type {}, or just {code} because the drive is empty.",
            phrase(intent)
        ),
        None => eprintln!("To go on, type {}", phrase(intent)),
    }
    eprintln!("Press Enter on its own to cancel.");
    eprint!("> ");
    let _ = std::io::stderr().flush();

    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer).ok()?;
    let answer = normalise_confirmation(&answer);
    (!answer.is_empty()).then_some(answer)
}

/// What was typed, with spaces tidied and letters in capitals, as the
/// phrase and code are written. The engine still checks every character.
fn normalise_confirmation(typed: &str) -> String {
    typed
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_uppercase()
}

fn verify(image: &Path, drive: u32, json: bool, quiet: bool) -> i32 {
    let cancel = CancelToken::new();
    let mut progress = if json || quiet {
        RawWriteProgressPrinter::silent()
    } else {
        RawWriteProgressPrinter::new(OutputFormat::Text)
    };
    let result = verify_drive_against_image(image, drive, &cancel, |event| progress.update(event));
    progress.finish();

    match result {
        Ok(report) => {
            if json {
                print!("{}", report.to_json_pretty());
            } else {
                print_verify_report(&report);
            }
            if report.matches {
                0
            } else {
                EXIT_NOT_READY
            }
        }
        Err(error) => {
            eprintln!("OSflux could not check the drive.");
            eprintln!("{error}");
            match error {
                VerifyError::DriveNotFound { .. } => {
                    eprintln!("Run osflux list to see which number each drive has.")
                }
                VerifyError::Device(_) => eprintln!(
                    "Reading a drive needs Administrator: open PowerShell as Administrator and run the same command again."
                ),
                _ => {}
            }
            1
        }
    }
}

fn print_verify_report(report: &VerifyReport) {
    if report.matches {
        println!(
            "Drive {} matches {}.",
            report.target_index, report.image_path
        );
    } else {
        println!(
            "Drive {} does not match {}.",
            report.target_index, report.image_path
        );
        if let Some(difference) = &report.difference {
            println!("difference: {difference}");
        }
    }
    println!("method: {}", report.method.as_str());
    match (report.method, report.files_compared) {
        (VerifyMethod::FileByFile, Some(files)) => println!(
            "compared: {files} files, {} in {}",
            format_size(report.bytes_compared),
            format_rate(report.bytes_compared, report.millis)
        ),
        _ => println!(
            "compared: {} of {} in {}",
            format_size(report.bytes_compared),
            format_size(report.image_bytes),
            format_rate(report.bytes_compared, report.millis)
        ),
    }
    if let Some(sha256) = &report.image_sha256 {
        println!("image sha256: {sha256}");
    }
    for extra in &report.extra_files {
        println!("extra on the drive: {extra}");
    }
    for skipped in &report.not_compared {
        println!("not compared: {skipped}");
    }
}

fn hash(path: &Path, json: bool) -> i32 {
    match sha256_file(path) {
        Ok((hash, size)) => {
            if json {
                println!(
                    "{{\n  \"path\": \"{}\",\n  \"sizeBytes\": {size},\n  \"sha256\": \"{hash}\"\n}}",
                    escape_json(&path.display().to_string())
                );
            } else {
                // The format of SHA256SUMS files and sha256sum.
                let name = path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string());
                println!("{hash}  {name}");
            }
            0
        }
        Err(error) => {
            eprintln!("OSflux could not read {}.", path.display());
            eprintln!("{error}");
            1
        }
    }
}

fn sha256_file(path: &Path) -> std::io::Result<(String, u64)> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    let mut size = 0u64;
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        size += read as u64;
    }
    let hash = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok((hash, size))
}

fn escape_json(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '"' => escaped.push_str("\\\""),
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            control if (control as u32) < 0x20 => {
                escaped.push_str(&format!("\\u{:04x}", control as u32))
            }
            other => escaped.push(other),
        }
    }
    escaped
}

/// Starts Studio from next to this program, the way double-clicking it
/// would, so Windows shows its Administrator prompt.
fn studio() -> i32 {
    let name = if cfg!(windows) {
        "osflux-studio.exe"
    } else {
        "osflux-studio"
    };
    let Some(path) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|folder| folder.join(name)))
        .filter(|path| path.is_file())
    else {
        eprintln!("OSflux could not find {name} next to this program.");
        eprintln!("Both programs come in the same release zip: keep them in the same folder.");
        return 1;
    };

    // Studio asks for Administrator in its manifest, which a plain process
    // start cannot satisfy; `start` goes through the shell, which shows the
    // prompt.
    let started = if cfg!(windows) {
        std::process::Command::new("cmd")
            .args(["/C", "start", ""])
            .arg(&path)
            .status()
            .map(|status| status.success())
    } else {
        std::process::Command::new(&path).spawn().map(|_| true)
    };
    match started {
        Ok(true) => 0,
        Ok(false) | Err(_) => {
            eprintln!("OSflux could not start {}.", path.display());
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_confirmations_are_tidied_not_loosened() {
        assert_eq!(
            normalise_confirmation("  osflux erase   target 2 7f3a \r\n"),
            "OSFLUX ERASE TARGET 2 7F3A"
        );
        assert_eq!(normalise_confirmation("\n"), "");
        // A different drive number stays different.
        assert_ne!(
            normalise_confirmation("OSFLUX ERASE TARGET 3 7F3A"),
            "OSFLUX ERASE TARGET 2 7F3A"
        );
    }

    #[test]
    fn json_strings_are_escaped() {
        assert_eq!(escape_json(r#"C:\a "b""#), r#"C:\\a \"b\""#);
        assert_eq!(escape_json("\u{1}"), "\\u0001");
    }

    #[test]
    fn hashes_a_file() {
        let path = std::env::temp_dir().join(format!("osflux-hash-{}.txt", std::process::id()));
        std::fs::write(&path, b"abc").unwrap();
        let (hash, size) = sha256_file(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            hash,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(size, 3);
    }
}

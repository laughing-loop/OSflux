//! The command line: subcommands, their options and their help.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};
use clap_complete::Shell;
use osflux_engine::DEFAULT_CHUNK_SIZE_BYTES;

const EXAMPLES: &str = "\
Examples:
  osflux list
  osflux info Win11_24H2_English_x64.iso
  osflux write Win11_24H2_English_x64.iso --to 2
  osflux verify Win11_24H2_English_x64.iso --drive 2
  osflux hash ubuntu-24.04-desktop-amd64.iso
  osflux completions powershell >> $PROFILE

Exit codes:
  0  done
  1  OSflux could not run the command (an unreadable image, a drive error)
  2  the command line was wrong
  3  blocked, refused or declined: a drive OSflux will not write to, a
     confirmation that did not match, a prompt answered no, or a drive that
     does not match its image

OSflux 0.1's flags (--list-devices, --intent, --write --execute and the rest)
still work.";

const WRITE_EXAMPLES: &str = "\
Examples:
  osflux write Win11_24H2_English_x64.iso --to 2
  osflux write Win11_24H2_English_x64.iso --to 2 --local-account Sam --bypass-requirements
  osflux write disk.img --to 2 --confirm \"OSFLUX ERASE TARGET 2 7F3A\" --yes

Run osflux list first to see which number each drive has. OSflux writes only
to removable drives: drives holding Windows, internal drives and external hard
disks are refused.

Every write needs the drive's confirmation: the phrase OSFLUX ERASE TARGET
<number> <code>, where the code is worked out from the drive itself, or just
the code when the drive is empty. OSflux shows it and asks for it; a script can
pass it with --confirm. No option skips it. --yes only skips the final
\"Type yes\" prompt.";

#[derive(Debug, Parser)]
#[command(
    name = "osflux",
    bin_name = "osflux",
    about = "OSflux: a safe USB writer",
    long_about = "OSflux: a safe USB writer. It writes disk images and Windows installer ISOs to USB sticks, \
refuses drives that hold Windows or are not removable, and reads every byte back to check it.",
    after_help = EXAMPLES,
    disable_version_flag = true,
    arg_required_else_help = true
)]
pub(crate) struct Cli {
    /// Print only results, prompts and errors: no progress, and no plan
    /// unless a prompt follows it.
    #[arg(short, long, global = true)]
    pub(crate) quiet: bool,

    /// Print the version and licence.
    #[arg(short = 'V', long)]
    pub(crate) version: bool,

    #[command(subcommand)]
    pub(crate) command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// List drives and say which ones OSflux may write to.
    List {
        /// Print JSON: a list of drives with their checks and contents.
        #[arg(long)]
        json: bool,
    },

    /// Write an image to a removable drive, erasing it.
    #[command(after_help = WRITE_EXAMPLES)]
    Write(WriteArgs),

    /// Check that a drive holds what writing an image put there.
    #[command(after_help = "\
Raw disk images and hybrid ISOs are compared byte for byte. A Windows
installer stick is compared file by file against the ISO, because its disk
and volume IDs are new each time it is written.

Exit codes: 0 the drive matches, 3 it does not, 1 the check could not run.")]
    Verify {
        /// The image the drive was written from.
        image: PathBuf,

        /// The drive's number, from osflux list.
        #[arg(long, value_name = "NUMBER")]
        drive: u32,

        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },

    /// Show what an image is and how OSflux would write it.
    Info {
        /// A disk image (.img) or ISO.
        image: String,

        /// Print the plan as JSON.
        #[arg(long)]
        json: bool,
    },

    /// Print a file's SHA-256, to compare with the one its website lists.
    Hash {
        file: PathBuf,

        /// Print the hash as JSON.
        #[arg(long)]
        json: bool,
    },

    /// Open OSflux Studio, the windowed app, from next to this program.
    Studio,

    /// Print a completion script for a shell.
    #[command(after_help = "\
Examples:
  PowerShell:  osflux completions powershell >> $PROFILE
  bash:        osflux completions bash > ~/.local/share/bash-completion/completions/osflux
  zsh:         osflux completions zsh > \"${fpath[1]}/_osflux\"")]
    Completions {
        #[arg(value_enum)]
        shell: Shell,
    },
}

#[derive(Debug, Args)]
pub(crate) struct WriteArgs {
    /// The disk image (.img) or ISO to write.
    pub(crate) image: String,

    /// The drive's number, from osflux list.
    #[arg(long, value_name = "NUMBER")]
    pub(crate) to: u32,

    /// The drive's confirmation phrase, or its code when the drive is empty,
    /// for scripts. Without it, OSflux shows the phrase and asks for it.
    #[arg(long, value_name = "PHRASE")]
    pub(crate) confirm: Option<String>,

    /// Skip the final "Type yes" prompt. The drive's confirmation is still
    /// needed.
    #[arg(long)]
    pub(crate) yes: bool,

    /// Do not read the written bytes back to check them. A faulty or
    /// fake-capacity drive would then go unnoticed.
    #[arg(long)]
    pub(crate) no_verify: bool,

    /// If a program keeps the drive open, force a dismount without asking
    /// (with --yes; otherwise OSflux asks).
    #[arg(long)]
    pub(crate) force_dismount: bool,

    /// Skip Setup's TPM 2.0, Secure Boot and 4 GB memory checks.
    #[arg(long, help_heading = "Windows Setup options")]
    pub(crate) bypass_requirements: bool,

    /// Create this local account instead of asking for a Microsoft account.
    #[arg(long, value_name = "NAME", help_heading = "Windows Setup options")]
    pub(crate) local_account: Option<String>,

    /// Answer the privacy questions with the choices that send the least
    /// data to Microsoft.
    #[arg(long, help_heading = "Windows Setup options")]
    pub(crate) skip_privacy_questions: bool,

    /// Stop Windows from turning on BitLocker device encryption by itself.
    #[arg(long, help_heading = "Windows Setup options")]
    pub(crate) no_auto_bitlocker: bool,

    /// Use this PC's region and keyboard settings instead of asking.
    #[arg(long, help_heading = "Windows Setup options")]
    pub(crate) copy_region: bool,

    /// Bytes written at a time.
    #[arg(long, value_name = "BYTES", default_value_t = DEFAULT_CHUNK_SIZE_BYTES, hide = true)]
    pub(crate) chunk_size: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("osflux").chain(args.iter().copied()))
    }

    #[test]
    fn the_command_line_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn write_needs_a_drive() {
        let error = parse(&["write", "disk.img"]).unwrap_err();
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
    }

    #[test]
    fn write_takes_its_options() {
        let cli = parse(&[
            "write",
            "win.iso",
            "--to",
            "2",
            "--confirm",
            "OSFLUX ERASE TARGET 2 7F3A",
            "--yes",
            "--local-account",
            "Sam",
            "--copy-region",
        ])
        .unwrap();
        let Some(Command::Write(args)) = cli.command else {
            panic!("not a write");
        };
        assert_eq!(args.image, "win.iso");
        assert_eq!(args.to, 2);
        assert_eq!(args.confirm.as_deref(), Some("OSFLUX ERASE TARGET 2 7F3A"));
        assert!(args.yes);
        assert!(!args.no_verify);
        assert_eq!(args.local_account.as_deref(), Some("Sam"));
        assert!(args.copy_region);
        assert_eq!(args.chunk_size, DEFAULT_CHUNK_SIZE_BYTES);
    }

    /// No option, hidden or not, stands in for the drive's confirmation.
    #[test]
    fn no_option_skips_the_confirmation() {
        let command = Cli::command();
        let write = command.find_subcommand("write").unwrap();
        let options: Vec<String> = write
            .get_arguments()
            .filter_map(|arg| arg.get_long().map(str::to_string))
            .collect();
        for option in &options {
            for word in ["force", "skip", "no-confirm", "unsafe", "bypass"] {
                let allowed = [
                    "force-dismount",
                    "skip-privacy-questions",
                    "bypass-requirements",
                ];
                assert!(
                    !option.contains(word) || allowed.contains(&option.as_str()),
                    "--{option} looks like it skips a check"
                );
            }
        }
        for bypass in ["--no-confirm", "--force", "--skip-confirmation", "--unsafe"] {
            assert!(parse(&["write", "disk.img", "--to", "2", bypass]).is_err());
        }
    }

    #[test]
    fn verify_names_the_drive() {
        let cli = parse(&["verify", "disk.img", "--drive", "3", "--json"]).unwrap();
        let Some(Command::Verify { drive, json, .. }) = cli.command else {
            panic!("not a verify");
        };
        assert_eq!(drive, 3);
        assert!(json);
    }

    #[test]
    fn drive_numbers_must_be_numbers() {
        let error = parse(&["verify", "disk.img", "--drive", "E:"]).unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::ValueValidation);
    }

    #[test]
    fn quiet_works_before_or_after_the_subcommand() {
        assert!(parse(&["--quiet", "list"]).unwrap().quiet);
        assert!(parse(&["list", "-q"]).unwrap().quiet);
    }

    #[test]
    fn completions_know_the_shells() {
        assert!(parse(&["completions", "powershell"]).is_ok());
        assert!(parse(&["completions", "bash"]).is_ok());
        assert!(parse(&["completions", "zsh"]).is_ok());
        assert!(parse(&["completions", "cmd"]).is_err());
    }
}

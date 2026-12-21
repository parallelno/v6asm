use anstream::eprintln as aeprintln;
use anstyle::{AnsiColor, Style};
use clap::Parser;
use std::path::PathBuf;
use v6_core::fdd::filesystem::Filesystem;
use v6_core::fdd::image::{DIRECTORY_START_OFFSET, FDD_SECTOR_LEN};

/// Red bold — error messages.
fn err_style() -> Style {
    AnsiColor::Red.on_default().bold()
}

/// Green bold — success/informational messages.
fn ok_style() -> Style {
    AnsiColor::Green.on_default().bold()
}

/// Wrap `text` in the ANSI codes of `style`, followed by a reset.
/// Escape sequences are emitted through `anstream`, which strips them
/// when the stream is not a terminal.
fn paint(style: Style, text: impl std::fmt::Display) -> String {
    format!("{style}{text}{}", style.render_reset())
}

/// v6fdd — Vector-06c FDD image utility
#[derive(Parser)]
#[command(name = "v6fdd", about = "FDD image utility for Vector-06c")]
struct Cli {
    /// Template FDD image (e.g., boot sector + OS)
    #[arg(short = 't', long = "template")]
    template: Option<PathBuf>,

    /// Flat program linked at $0100 for the stock Vector-06c boots v3.0 ROM
    #[arg(long, value_name = "PROGRAM", conflicts_with = "template")]
    boot: Option<PathBuf>,

    /// Files to add to the FDD image (can be repeated)
    #[arg(short = 'i', long = "input")]
    input: Vec<PathBuf>,

    /// Output FDD image file
    #[arg(short = 'o', long = "output", required = true)]
    output: PathBuf,
}

fn main() {
    env_logger::init();
    let cli = Cli::parse();

    let mut fs = if let Some(ref tpl) = cli.template {
        let data = std::fs::read(tpl).unwrap_or_else(|e| {
            aeprintln!("{} reading template file {:?}: {}", paint(err_style(), "Error"), tpl, e);
            std::process::exit(1);
        });
        Filesystem::from_bytes(&data)
    } else {
        Filesystem::new()
    };

    if let Some(path) = &cli.boot {
        let program = std::fs::read(path).unwrap_or_else(|e| {
            aeprintln!("{} reading boot program {path:?}: {e}", paint(err_style(), "Error"));
            std::process::exit(1);
        });
        if let Err(error) = install_boot(&mut fs.bytes, &program) {
            aeprintln!("{} installing boot program {path:?}: {error}", paint(err_style(), "Error"));
            std::process::exit(1);
        }
    }

    for input_path in &cli.input {
        let data = std::fs::read(input_path).unwrap_or_else(|e| {
            aeprintln!("{} reading input file {:?}: {}", paint(err_style(), "Error"), input_path, e);
            std::process::exit(1);
        });
        let basename = input_path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "UNKNOWN".to_string());

        match fs.save_file(&basename, &data) {
            Some(free) => {
                aeprintln!(
                    "{}",
                    paint(ok_style(), format!("Saved {} ({} bytes), free space: {} bytes", basename, data.len(), free))
                );
            }
            None => {
                aeprintln!("{}", paint(err_style(), format!("Disk full, cannot save {}", basename)));
                std::process::exit(1);
            }
        }
    }

    // Ensure output directory exists
    if let Some(parent) = cli.output.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).unwrap_or_else(|e| {
                aeprintln!("{} creating output directory: {}", paint(err_style(), "Error"), e);
                std::process::exit(1);
            });
        }
    }

    std::fs::write(&cli.output, &fs.bytes).unwrap_or_else(|e| {
        aeprintln!("{} writing output file {:?}: {}", paint(err_style(), "Error"), cli.output, e);
        std::process::exit(1);
    });

    aeprintln!("{}", paint(ok_style(), format!("FDD image written to {:?}", cli.output)));
}

const STOCK_PROGRAM_OFFSET: usize = 0x80;
const STOCK_PROGRAM_MAX: usize = DIRECTORY_START_OFFSET - STOCK_PROGRAM_OFFSET;

fn install_boot(image: &mut [u8], program: &[u8]) -> Result<(), String> {
    if program.is_empty() || program.len() > STOCK_PROGRAM_MAX {
        return Err(format!("program must be 1 to {STOCK_PROGRAM_MAX} bytes"));
    }

    // The firmware loads sector 1 at $0080, so file offset $0080 becomes RAM $0100.
    let end = STOCK_PROGRAM_OFFSET + program.len();
    let sectors = end.div_ceil(FDD_SECTOR_LEN);
    image[..sectors * FDD_SECTOR_LEN].fill(0);
    image[4] = sectors as u8;
    image[0x1f] = image[..0x1f]
        .iter()
        .fold(0x66u8, |sum, &byte| sum.wrapping_add(byte));
    image[STOCK_PROGRAM_OFFSET..end].copy_from_slice(program);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_blank_and_template_only_images() {
        let blank = Cli::try_parse_from(["v6fdd", "-o", "blank.fdd"]).unwrap();
        assert!(blank.input.is_empty());
        let template =
            Cli::try_parse_from(["v6fdd", "-t", "base.fdd", "-o", "copy.fdd"]).unwrap();
        assert!(template.input.is_empty());
    }

    #[test]
    fn boot_counts_the_header_when_the_program_spills_into_another_sector() {
        let mut fs = Filesystem::new();
        let program = vec![0x76; 897];
        install_boot(&mut fs.bytes, &program).unwrap();
        assert_eq!(fs.bytes[4], 2);
        assert_eq!(fs.bytes[0x1f], 0x68);
        assert_eq!(&fs.bytes[0x80..0x401], &program);
        assert!(fs.bytes[0x401..0x800].iter().all(|&byte| byte == 0));
    }

    #[test]
    fn boot_fits_up_to_the_directory_and_rejects_larger_or_empty_programs() {
        let mut fs = Filesystem::new();
        install_boot(&mut fs.bytes, &vec![0x76; STOCK_PROGRAM_MAX]).unwrap();
        assert_eq!(fs.bytes[4], 40);
        assert_eq!(fs.bytes[DIRECTORY_START_OFFSET - 1], 0x76);
        assert_eq!(fs.bytes[DIRECTORY_START_OFFSET], 0xe5);
        assert!(install_boot(&mut fs.bytes, &[]).is_err());
        assert!(install_boot(&mut fs.bytes, &vec![0; STOCK_PROGRAM_MAX + 1]).is_err());
    }
}

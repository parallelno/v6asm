use std::path::{Path, PathBuf};
use std::process;
use std::time::Instant;

use anstream::eprintln as aeprintln;
use clap::{CommandFactory, Parser};
use v6_core::assembler::{Assembler, OutputFormat};
use v6_core::diagnostics::{AsmError, AsmResult};
use v6_core::output::{generate_listing, generate_rom, rom_start_address, write_debug_companion, write_listing, write_object, write_rom, ObjConfig, RomConfig};
use v6_core::paths::PathResolver;
use v6_core::preprocessor;
use v6_core::project::CpuMode;
use v6_core::symbols::SymbolTable;

mod style;

/// Embedded source template
const TEMPLATE_ASM: &str = include_str!("templates/main.asm");
const VERSION: &str = env!("V6ASM_VERSION");
const ABOUT: &str = concat!(
    "Intel 8080/Z80 assembler, version ",
    env!("V6ASM_VERSION"),
    "\n",
    "(c) Aleksandr Fedotovskikh <mailforfriend@gmail.com>",
);

/// v6asm — Vector-06c Assembler
#[derive(Parser)]
#[command(
    name = "v6asm",
    about = ABOUT,
    disable_version_flag = true
)]
struct Cli {
    /// Assembly source file (.asm) to compile
    source: Option<PathBuf>,

    /// Initialize a new project with the given name
    #[arg(short = 'i', long = "init")]
    init: Option<String>,

    /// Output ROM path (default: <source>.rom)
    #[arg(short = 'o', long = "output")]
    output: Option<PathBuf>,

    /// Target CPU: i8080 (default) or z80
    #[arg(short = 'c', long = "cpu", default_value = "i8080")]
    cpu: String,

    /// Output format: rom (default) or obj/elf (relocatable ELF object)
    #[arg(short = 'f', long = "format", default_value = "rom")]
    format: String,

    /// ROM size alignment in bytes
    #[arg(short = 'a', long = "rom-align", default_value = "1")]
    rom_align: u16,

    /// Suppress .print output
    #[arg(short = 'q', long = "quiet")]
    quiet: bool,

    /// Extra diagnostics
    #[arg(short = 'V', long = "verbose")]
    verbose: bool,

    /// Generate listing file (.lst) alongside the ROM
    #[arg(short = 'l', long = "lst")]
    lst: bool,

    /// Emit DWARF v4 metadata; ROM output also writes a companion ELF
    #[arg(short = 'g', long = "debug")]
    debug: bool,

    /// Debug companion ELF path for direct ROM output (implies --debug)
    #[arg(long = "debug-elf")]
    debug_elf: Option<PathBuf>,

    /// Additional directories searched for .include, .incbin, and .filesize paths
    #[arg(short = 'I', long = "include-dir")]
    include_dirs: Vec<PathBuf>,

    /// Pre-define a symbol: NAME or NAME=VALUE (decimal or 0x hex)
    #[arg(short = 'D', long = "define")]
    defines: Vec<String>,

    /// Print version information
    #[arg(short = 'v', long = "version")]
    version: bool,
}

fn main() {
    env_logger::init();
    let cli = Cli::parse();
    let started_at = Instant::now();

    if cli.version {
        println!("{}", version_string());
        return;
    }

    let result = if let Some(ref name) = cli.init {
        cmd_init(name)
    } else if let Some(ref source_path) = cli.source {
        cmd_assemble(source_path, &cli)
    } else {
        let mut cmd = Cli::command();
        cmd.print_help().unwrap();
        println!();
        return;
    };

    if let Err(e) = result {
        print_error(&e);
        process::exit(1);
    }

    if cli.source.is_some() {
        aeprintln!(
            "{}",
            style::paint(style::success(), format!("Compilation completed in {}", format_elapsed_time(started_at.elapsed())))
        );
    }
}

fn version_string() -> &'static str {
    VERSION
}

#[cfg(test)]
fn render_help_text() -> String {
    use clap::CommandFactory;

    let mut command = Cli::command();
    command.render_help().to_string()
}

fn format_elapsed_time(elapsed: std::time::Duration) -> String {
    let elapsed_seconds = elapsed.as_secs_f64();

    if elapsed_seconds >= 3600.0 {
        format!("{:.3} hours", elapsed_seconds / 3600.0)
    } else if elapsed_seconds >= 1.0 {
        format!("{:.3} seconds", elapsed_seconds)
    } else {
        format!("{:.0} ms", elapsed.as_secs_f64() * 1000.0)
    }
}

fn print_error(e: &AsmError) {
    // Red severity label; the message itself stays plain for easy selection.
    aeprintln!("{} {}", style::paint(style::error(), "error:"), e.message);

    // Cyan location line.
    if let Some(ref loc) = e.location {
        let where_ = if loc.col > 0 {
            format!("  --> {}:{}:{}", loc.file, loc.line, loc.col)
        } else {
            format!("  --> {}:{}", loc.file, loc.line)
        };
        aeprintln!("{}", style::paint(style::location(), where_));
    }

    // Source excerpt with a red caret pointing at the offending column.
    if let Some(ref src) = e.source_line {
        aeprintln!("   |");
        aeprintln!("   | {}", src);
        if let Some(ref loc) = e.location {
            if loc.col > 0 {
                aeprintln!("   | {}{}", " ".repeat(loc.col - 1), style::paint(style::error(), "^"));
            }
        }
    }

    // Cyan context notes (e.g. macro invocation chains).
    for note in &e.notes {
        aeprintln!("{} {}", style::paint(style::note(), "= note:"), note);
    }
    if let Some(help) = &e.help {
        aeprintln!("{} {}", style::paint(style::note(), "= help:"), help);
    }
    aeprintln!();
}

// ---- Init command ----

#[cfg(test)]
mod tests {
    use super::{format_elapsed_time, render_help_text, version_string, Cli};
    use crate::ABOUT;
    use clap::Parser;
    use std::time::Duration;

    #[test]
    fn formats_subsecond_durations_in_milliseconds() {
        assert_eq!(format_elapsed_time(Duration::from_millis(39)), "39 ms");
    }

    #[test]
    fn formats_second_durations_in_seconds() {
        assert_eq!(format_elapsed_time(Duration::from_millis(1234)), "1.234 seconds");
    }

    #[test]
    fn formats_hour_durations_in_hours() {
        assert_eq!(format_elapsed_time(Duration::from_secs(5400)), "1.500 hours");
    }

    #[test]
    fn parses_requested_short_flags() {
        let cli = Cli::try_parse_from([
            "v6asm",
            "main.asm",
            "-c",
            "z80",
            "-a",
            "16",
            "-l",
            "-g",
            "--debug-elf",
            "out.elf",
            "-o",
            "out.rom",
            "-V",
        ]).unwrap();

        assert_eq!(cli.source.as_deref(), Some(std::path::Path::new("main.asm")));
        assert_eq!(cli.cpu, "z80");
        assert_eq!(cli.rom_align, 16);
        assert!(cli.lst);
        assert!(cli.debug);
        assert_eq!(cli.debug_elf.as_deref(), Some(std::path::Path::new("out.elf")));
        assert!(cli.verbose);
    }

    #[test]
    fn parses_init_short_flag() {
        let cli = Cli::try_parse_from(["v6asm", "-i", "demo"]).unwrap();
        assert_eq!(cli.init.as_deref(), Some("demo"));
    }

    #[test]
    fn parses_version_flag() {
        let cli = Cli::try_parse_from(["v6asm", "-v"]).unwrap();
        assert!(cli.version);
    }

    #[test]
    fn help_text_starts_with_custom_header() {
        let help = render_help_text();
        assert!(help.starts_with(ABOUT));
        assert!(help.contains("-i, --init"));
        assert!(help.contains("-v, --version"));
    }

    #[test]
    fn help_text_describes_both_debug_output_modes() {
        let help = render_help_text();
        assert!(help.contains("-g, --debug"));
        assert!(help.contains("ROM output also writes a companion ELF"));
        assert!(help.contains("--debug-elf <DEBUG_ELF>"));
    }

    #[test]
    fn version_string_comes_from_build_metadata() {
        assert_eq!(version_string(), env!("V6ASM_VERSION"));
        assert!(version_string().contains('-'));
    }

    #[test]
    fn parses_define_flags() {
        let cli = Cli::try_parse_from(["v6asm", "main.asm", "-D", "FOO=42", "-D", "BAR=0xFF", "-D", "FLAG"]).unwrap();
        assert_eq!(cli.defines, vec!["FOO=42", "BAR=0xFF", "FLAG"]);
    }

    #[test]
    fn parse_define_decimal() {
        assert_eq!(super::parse_define("FOO=42").unwrap(), ("FOO", 42));
    }

    #[test]
    fn parse_define_hex() {
        assert_eq!(super::parse_define("ADDR=0xFF").unwrap(), ("ADDR", 255));
    }

    #[test]
    fn parse_define_no_value_defaults_to_1() {
        assert_eq!(super::parse_define("FLAG").unwrap(), ("FLAG", 1));
    }

    #[test]
    fn parse_define_empty_name_errors() {
        assert!(super::parse_define("=5").is_err());
    }
}

fn cmd_init(name: &str) -> Result<(), AsmError> {
    let asm_file = format!("{}.asm", name);

    if Path::new(&asm_file).exists() {
        return Err(AsmError::new(format!("{} already exists", asm_file)));
    }

    std::fs::write(&asm_file, TEMPLATE_ASM)
        .map_err(|e| AsmError::new(format!("Cannot write {}: {}", asm_file, e)))?;

    aeprintln!("{}", style::paint(style::success(), format!("Created source: {}", asm_file)));
    Ok(())
}

// ---- Assemble command ----

/// Parse a `-D` define string of the form `NAME` or `NAME=VALUE`.
/// VALUE may be decimal or hex (0x prefix). Returns (name, value).
fn parse_define(s: &str) -> AsmResult<(&str, i64)> {
    if let Some((name, val_str)) = s.split_once('=') {
        let name = name.trim();
        let val_str = val_str.trim();
        if name.is_empty() {
            return Err(AsmError::new(format!("Invalid -D argument '{}': name is empty", s)));
        }
        let value = if let Some(hex) = val_str.strip_prefix("0x").or_else(|| val_str.strip_prefix("0X")) {
            i64::from_str_radix(hex, 16)
                .map_err(|_| AsmError::new(format!("Invalid -D argument '{}': bad hex value", s)))?
        } else {
            val_str.parse::<i64>()
                .map_err(|_| AsmError::new(format!("Invalid -D argument '{}': bad integer value", s)))?
        };
        Ok((name, value))
    } else {
        let name = s.trim();
        if name.is_empty() {
            return Err(AsmError::new("Invalid -D argument: name is empty".to_string()));
        }
        Ok((name, 1))
    }
}

fn cmd_assemble(source_path: &Path, cli: &Cli) -> Result<(), AsmError> {
    if !source_path.exists() {
        return Err(AsmError::new(format!("Source file not found: {}", source_path.display())));
    }

    // Path operands resolve against the invocation's working directory, not
    // the entry file's directory.
    let compilation_dir = std::env::current_dir()
        .map_err(|e| AsmError::new(format!("Cannot determine current directory: {}", e)))?;
    let entry_source = if source_path.is_absolute() {
        source_path.to_path_buf()
    } else {
        compilation_dir.join(source_path)
    };
    let resolver = PathResolver::new(compilation_dir.clone(), &cli.include_dirs);

    // Preprocess sources
    let mut symbols = SymbolTable::new();

    // Pre-define symbols from -D flags
    for define in &cli.defines {
        let (name, value) = parse_define(define)?;
        symbols.define_constant(name, value, "<cli>", 0)
            .map_err(|e| AsmError::new(format!("-D {}: {}", define, e.message)))?;
    }

    let read_file_fn = |path: &Path| -> AsmResult<String> {
        std::fs::read_to_string(path)
            .map_err(|e| AsmError::new(format!("Cannot read {}: {}", path.display(), e)))
    };
    let program = preprocessor::preprocess(&entry_source, &resolver, &mut symbols, &read_file_fn)?;

    // Assemble
    let cpu_mode = match cli.cpu.as_str() {
        "z80" => CpuMode::Z80,
        _ => CpuMode::I8080,
    };

    let output_format = match cli.format.to_ascii_lowercase().as_str() {
        "rom" => OutputFormat::Rom,
        "obj" | "elf" | "o" => OutputFormat::Obj,
        other => {
            return Err(AsmError::new(format!(
                "Unknown output format '{}' (expected 'rom' or 'obj')",
                other
            )));
        }
    };

    if cli.debug_elf.is_some() && output_format == OutputFormat::Obj {
        return Err(AsmError::new("--debug-elf is only supported with ROM output"));
    }

    let mut asm = Assembler::new(cpu_mode, compilation_dir, &cli.include_dirs);
    asm.set_entry_source(entry_source);
    asm.quiet = cli.quiet;
    asm.output_format = output_format;
    asm.symbols = symbols;
    asm.original_sources = program.sources;
    asm.include_sites = program.includes;

    asm.assemble(&program.lines)?;

    if output_format == OutputFormat::Obj {
        if cli.rom_align > 1 {
            aeprintln!("{} --rom-align is ignored in object mode", style::paint(style::warning(), "warning:"));
        }
        let obj_path = cli.output.clone().unwrap_or_else(|| {
            source_path.with_extension("o")
        });
        if let Some(parent) = obj_path.parent() {
            if !parent.as_os_str().is_empty() && !parent.exists() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| AsmError::new(format!("Cannot create output directory: {}", e)))?;
            }
        }
        write_object(&asm, &ObjConfig { debug: cli.debug }, &obj_path)?;
        let total: usize = asm.obj.sections.iter().map(|s| s.size as usize).sum();
        aeprintln!(
            "{}",
            style::paint(style::success(), format!(
                "OBJ: {} sections, {} bytes, written to {}",
                asm.obj.sections.len(),
                total,
                obj_path.display()
            ))
        );

        if cli.lst {
            let lst_path = obj_path.with_extension("lst");
            let listing = generate_listing(&asm);
            write_listing(&listing, &lst_path)?;
            if cli.verbose {
                aeprintln!("{}", style::paint(style::dim(), format!("Listing written to {}", lst_path.display())));
            }
        }
        return Ok(());
    }

    // Generate ROM
    let rom_config = RomConfig {
        rom_align: cli.rom_align,
    };
    let rom = generate_rom(&asm, &rom_config);

    let rom_path = cli.output.clone().unwrap_or_else(|| {
        source_path.with_extension("rom")
    });

    // Ensure output directory exists
    if let Some(parent) = rom_path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            std::fs::create_dir_all(parent)
                .map_err(|e| AsmError::new(format!("Cannot create output directory: {}", e)))?;
        }
    }

    write_rom(&rom, &rom_path)?;

    if cli.debug || cli.debug_elf.is_some() {
        let debug_elf_path = cli.debug_elf.clone().unwrap_or_else(|| rom_path.with_extension("elf"));
        write_debug_companion(&asm, &rom_config, &debug_elf_path)?;
        if cli.verbose {
            aeprintln!("{}", style::paint(style::dim(), format!("Debug ELF written to {}", debug_elf_path.display())));
        }
    }

    let start = rom_start_address(&asm);
    aeprintln!(
        "{}",
        style::paint(style::success(), format!(
            "ROM: {} bytes, start: 0x{:04X}, written to {}",
            rom.len(),
            start,
            rom_path.display()
        ))
    );

    // Generate listing file
    if cli.lst {
        let lst_path = rom_path.with_extension("lst");
        let listing = generate_listing(&asm);
        write_listing(&listing, &lst_path)?;
        if cli.verbose {
            aeprintln!("{}", style::paint(style::dim(), format!("Listing written to {}", lst_path.display())));
        }
    }

    Ok(())
}

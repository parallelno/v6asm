use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::diagnostics::{AsmError, AsmResult, SourceLocation};
use crate::encoding::{Encoding, EncodingCase, EncodingType};
use crate::expr::{eval_expr, eval_expr_reloc, eval_expr_with_failure, parse_expression, ByteOp, EvalFailure, Expr, RelocValue, SymValue};
use crate::instructions::{encode_instruction, ParsedOperand};
use crate::lexer::{tokenize_line, LocatedToken, Token};
use crate::object::section::{Reloc, RelocKind, Section};
use crate::paths::{source_display, PathResolver};
use crate::parser::{self, Directive, ParsedLine, PackKind, PrintArg, TextItem};
use crate::preprocessor::{IncludeSite, SourceLine, OriginalSource, ExpansionKind, MacroInvocationResult, expand_macro, parse_macro_invocation, split_leading_label};
use crate::project::CpuMode;
use crate::symbols::{StructDef, StructField, StructFieldType, SymbolTable};

const MAX_LOOP_ITERATIONS: usize = 100_000;

/// Retained optional-block ownership in final section-relative/ROM coordinates.
#[derive(Debug, Clone)]
pub struct DebugFunctionRegion {
    pub section: Option<usize>,
    pub start: u32,
    pub end: u32,
}

/// Output backend selected for an assembly run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    /// Fully-located flat ROM image (default).
    Rom,
    /// Relocatable ELF32 object (`ET_REL`, `EM_V6C`).
    Obj,
}

/// Object-mode state: sections, the active section, and symbol bindings.
pub struct ObjectState {
    /// Sections in creation order; index 0 is the default `.text`.
    pub sections: Vec<Section>,
    /// Index of the currently active section.
    pub active: usize,
    /// Names (original case) marked `.globl`/`.global`.
    pub globls: Vec<String>,
    /// Names (original case) marked `.weak`.
    pub weaks: Vec<String>,
    /// Names (original case) marked `.local`.
    pub locals: Vec<String>,
    /// Set when `.globl *` is used — export all module-level symbols.
    pub glob_all: bool,
}

impl ObjectState {
    fn new() -> Self {
        Self {
            sections: vec![Section::new(
                ".text",
                Section::default_flags(".text"),
                Section::default_type(".text"),
            )],
            active: 0,
            globls: Vec::new(),
            weaks: Vec::new(),
            locals: Vec::new(),
            glob_all: false,
        }
    }

    /// Find an existing section by name or create a new one, returning its index.
    fn section_index(&mut self, name: &str) -> usize {
        if let Some(idx) = self.sections.iter().position(|s| s.name == name) {
            idx
        } else {
            self.create_section(name)
        }
    }

    /// Create a distinct section even when another section has the same name.
    fn create_section(&mut self, name: &str) -> usize {
        let flags = Section::default_flags(name);
        let sh_type = Section::default_type(name);
        self.sections.push(Section::new(name, flags, sh_type));
        self.sections.len() - 1
    }
}

/// Output buffer for assembled code (sparse 64KB address space)
pub struct OutputBuffer {
    data: Vec<Option<u8>>,
    min_addr: Option<u16>,
    max_addr: Option<u16>,
    write_count: usize,
}

impl OutputBuffer {
    pub fn new() -> Self {
        Self {
            data: vec![None; 65536],
            min_addr: None,
            max_addr: None,
            write_count: 0,
        }
    }

    pub fn write_byte(&mut self, addr: u16, byte: u8) {
        self.data[addr as usize] = Some(byte);
        self.min_addr = Some(self.min_addr.map_or(addr, |m: u16| m.min(addr)));
        self.max_addr = Some(self.max_addr.map_or(addr, |m: u16| m.max(addr)));
        self.write_count += 1;
    }

    pub fn write_bytes(&mut self, start_addr: u16, bytes: &[u8]) {
        for (i, &b) in bytes.iter().enumerate() {
            self.write_byte(start_addr.wrapping_add(i as u16), b);
        }
    }

    /// Extract the contiguous ROM bytes
    pub fn extract_rom(&self) -> Vec<u8> {
        let min = match self.min_addr {
            Some(a) => a as usize,
            None => return Vec::new(),
        };
        let max = match self.max_addr {
            Some(a) => a as usize,
            None => return Vec::new(),
        };
        let mut rom = Vec::with_capacity(max - min + 1);
        for i in min..=max {
            rom.push(self.data[i].unwrap_or(0));
        }
        rom
    }

    pub fn min_addr(&self) -> Option<u16> {
        self.min_addr
    }

    pub fn max_addr(&self) -> Option<u16> {
        self.max_addr
    }

    pub fn read_byte(&self, addr: u16) -> Option<u8> {
        self.data[addr as usize]
    }

    pub fn write_count(&self) -> usize {
        self.write_count
    }
}

/// A single entry for the listing file
#[derive(Debug, Clone)]
pub struct ListingLine {
    pub file: String,
    pub line_num: usize,
    pub text: String,
    pub addr: u16,
    pub byte_count: usize,
    /// If this line is from a macro expansion
    pub macro_expansion: bool,
}

/// Kind of output represented by a debug metadata row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmissionKind {
    Instruction,
    Data,
    Storage,
    Padding,
}

/// A source-level instruction range, recorded independently of listing output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DebugLineRow {
    /// Object section index, or `None` for direct ROM output.
    pub section: Option<usize>,
    /// Section-relative offset in object mode, or absolute address in ROM mode.
    pub offset_or_address: u32,
    pub byte_len: u32,
    pub file: String,
    pub line_num: usize,
    pub column: u32,
    pub is_stmt: bool,
    pub kind: EmissionKind,
    /// The macro invocation identity, if this row came from expansion.
    pub macro_context: Option<String>,
    /// Definition and invocation sites for each nested macro expansion.
    pub expansion: Vec<crate::preprocessor::ExpansionSite>,
    /// The macro body line this row's text was expanded from, mirroring
    /// `SourceLine.origin` (`None` for non-expanded rows).
    pub origin: Option<(String, usize)>,
}

/// Assembler settings that can be modified by .setting
#[derive(Debug, Clone)]
pub struct AssemblerSettings {
    pub optional_enabled: bool,
    /// In object mode, controls how `.optional` blocks are emitted:
    /// `Some(true)` = each block in its own section (link-time pruning),
    /// `Some(false)` = assemble-time pruning, `None` = format default
    /// (sections in object mode, prune otherwise).
    pub optional_sections: Option<bool>,
    /// Mirrors the preprocessor-level `force_once` setting for test assertions.
    pub force_once: bool,
}

impl Default for AssemblerSettings {
    fn default() -> Self {
        Self {
            optional_enabled: true,
            optional_sections: None,
            force_once: false,
        }
    }
}

/// Effective strategy for handling an `.optional` block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OptionalStrategy {
    /// Assemble-time pruning of unreferenced blocks.
    Prune,
    /// Emit each block into its own ELF section (object mode only).
    Sections,
    /// Always include every block in the current section.
    IncludeAll,
}

/// What to do with a resolved `.optional` block.
enum OptionalAction {
    /// Drop the block (assemble-time pruning).
    Skip,
    /// Process the block in the current section.
    IncludeHere,
    /// Process the block in a dedicated section with the given name.
    IncludeInSection(String),
}

/// The kind of dedicated section an `.optional` block maps to in `sections`
/// mode, based on its contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OptionalBlockClass {
    /// Contains instructions/macros — `.text.<label>`.
    Code,
    /// Emits initialized bytes — `.data.<label>`.
    Data,
    /// Only reserves space via `.storage` (no bytes) — `.bss.<label>`.
    Bss,
}

/// The main assembler context
pub struct Assembler {
    pub symbols: SymbolTable,
    pub output: OutputBuffer,
    pub listing_data: Vec<ListingLine>,
    /// Machine-readable instruction ranges used by debug metadata writers.
    pub debug_rows: Vec<DebugLineRow>,
    pub debug_function_regions: Vec<DebugFunctionRegion>,
    pub original_sources: Vec<OriginalSource>,
    /// Include occurrences recorded by preprocessing, consumed by the listing writer.
    pub include_sites: Vec<IncludeSite>,
    pub pc: u16,
    pub cpu_mode: CpuMode,
    pub encoding: Encoding,
    pub settings: AssemblerSettings,
    pub errors: Vec<AsmError>,
    pub quiet: bool,
    /// Selected output backend.
    pub output_format: OutputFormat,
    /// Object-mode state (only meaningful when `output_format == Obj`).
    pub obj: ObjectState,
    /// Shared directive path search configuration (compilation directory and
    /// include directories).
    resolver: PathResolver,
    /// Absolute path of the entry source, used for `DW_AT_name`.
    entry_source: Option<PathBuf>,

    // Tracking for .optional blocks
    _optional_stack: Vec<OptionalBlock>,
    _optional_blocks: Vec<OptionalBlockInfo>,

    /// Pending section alignment from a `.align` directive, applied to the next
    /// section entered via `.section`/`.optional` (object mode). 1 = none.
    pending_align: u32,

    /// True once the `.pack` arena has been laid out in the current pass.
    pack_laid_out: bool,
    /// Absolute base address of the pack arena (ROM mode).
    pack_arena_base: u16,
    /// Total size of the pack arena in bytes.
    pack_arena_size: u32,

    // Loop/if expansion depth tracking
    macro_depth: usize,

    /// Active `.struct` definition collection state (pass 1 only).
    struct_builder: Option<StructBuilder>,
    /// Field name awaiting its type inside a `.struct` body.
    pending_field: Option<String>,

    /// True while assembling pass 2. Pack-block collection runs in both passes;
    /// declarations that may only be registered once (`.struct` definitions)
    /// consult this to avoid re-defining themselves on the second scan.
    in_pass2: bool,
}

/// Collection state for a `.struct` ... `.endstruct` block (pass 1).
struct StructBuilder {
    name: String,
    extends: Option<String>,
    /// Field declarations in source order: (name, type).
    fields: Vec<(String, StructFieldType)>,
    file: String,
    line: usize,
}

struct OptionalBlock {
    _start_idx: usize,
    _symbols_defined: Vec<String>,
}

struct OptionalBlockInfo {
    _start_line_idx: usize,
    _end_line_idx: usize,
    _symbols_defined: Vec<String>,
}

impl Assembler {
    /// Create an assembler whose directive paths resolve against
    /// `compilation_dir` (the invocation's working directory) and the ordered
    /// `include_dirs`.
    pub fn new(cpu_mode: CpuMode, compilation_dir: PathBuf, include_dirs: &[PathBuf]) -> Self {
        Self {
            symbols: SymbolTable::new(),
            output: OutputBuffer::new(),
            listing_data: Vec::new(),
            debug_rows: Vec::new(),
            debug_function_regions: Vec::new(),
            original_sources: Vec::new(),
            include_sites: Vec::new(),
            pc: 0,
            cpu_mode,
            encoding: Encoding::default(),
            settings: AssemblerSettings::default(),
            errors: Vec::new(),
            quiet: false,
            output_format: OutputFormat::Rom,
            obj: ObjectState::new(),
            resolver: PathResolver::new(compilation_dir, include_dirs),
            entry_source: None,
            _optional_stack: Vec::new(),
            _optional_blocks: Vec::new(),
            pending_align: 1,
            pack_laid_out: false,
            pack_arena_base: 0,
            pack_arena_size: 0,
            macro_depth: 0,
            struct_builder: None,
            pending_field: None,
            in_pass2: false,
        }
    }

    /// Compilation directory: the invocation's working directory. Used as
    /// `DW_AT_comp_dir` and as the base for shortening source paths.
    pub fn compilation_dir(&self) -> &Path {
        self.resolver.compilation_dir()
    }

    /// Path resolver shared with preprocessing.
    pub fn resolver(&self) -> &PathResolver {
        &self.resolver
    }

    /// Entry source used for `DW_AT_name`.
    pub fn entry_source(&self) -> Option<&Path> {
        self.entry_source.as_deref()
    }

    /// Record the entry source path for debug metadata.
    pub fn set_entry_source(&mut self, entry_source: PathBuf) {
        self.entry_source = Some(entry_source);
    }

    /// Assemble preprocessed source lines (two-pass)
    pub fn assemble(&mut self, lines: &[SourceLine]) -> AsmResult<()> {
        // Pass 1: Collect symbols and sizes
        self.in_pass2 = false;
        self.reset_object_state();
        self.pass1(lines)?;

        // Resolve deferred constants
        self.resolve_deferred_constants()?;

        // Pass 2: Generate code
        self.in_pass2 = true;
        self.symbols.reset_for_pass2();
        self.symbols.reset_macro_call_count();
        self.pc = 0;
        self.encoding = Encoding::default();
        self.debug_rows.clear();
        self.debug_function_regions.clear();
        self.reset_object_state();
        self.pass2(lines)?;

        Ok(())
    }

    /// Reset object-mode sections/bindings to their initial state. Section
    /// creation order is deterministic, so section indices recorded for symbols
    /// in pass 1 remain valid in pass 2.
    fn reset_object_state(&mut self) {
        if self.output_format == OutputFormat::Obj {
            self.obj = ObjectState::new();
        }
        self.pending_align = 1;
        self.pack_laid_out = false;
        self.pack_arena_base = 0;
        self.pack_arena_size = 0;
    }

    fn pass1(&mut self, lines: &[SourceLine]) -> AsmResult<()> {
        self.process_lines_pass1(lines)
    }

    fn process_lines_pass1(&mut self, lines: &[SourceLine]) -> AsmResult<()> {
        let mut i = 0;
        while i < lines.len() {
            let line = &lines[i];

            match parse_macro_invocation(&line.text, &self.symbols) {
                MacroInvocationResult::KnownMacro(macro_name, args) => {
                    // A label may share its line with the macro call
                    // (`@h05: COPY_SPRITE_TO_SCR(5)`). The statement is replaced
                    // by the expansion, so the label has to be defined here: it
                    // belongs to the enclosing scope and marks the address where
                    // the expansion starts.
                    self.define_leading_label(line)?;
                    self.expand_macro_pass1(line, &macro_name, &args)
                        .map_err(|e| e.ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)))?;
                    i += 1;
                    continue;
                }
                MacroInvocationResult::UndefinedMacro(name) => {
                    // A struct instance initializer (`name(f=v, ...)`) parses
                    // like a macro invocation; when the name is a defined
                    // struct, fall through to the normal parse path.
                    if self.symbols.get_struct(&name).is_none() {
                        return Err(AsmError::new(format!(
                            "Undefined macro or struct '{}'. Use '.macro {} (...) .endmacro' or '.struct {} ... .ends' to define it first.",
                            name, name, name
                        ))
                        .ensure_location(line.diag_file(), line.diag_line()));
                    }
                }
                MacroInvocationResult::NotAMacroCall => {}
            }

            let tokens = tokenize_line(&line.text, line.diag_file(), line.diag_line())
                .map_err(|e| e.ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)))?;
            if tokens.is_empty() {
                i += 1;
                continue;
            }

            let tokens = self
                .expand_struct_indexing(&tokens)
                .map_err(|e| e.ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)))?;

            let parsed = parser::parse_line(&tokens, self.cpu_mode)
                .map_err(|e| e.ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)))?;
            if parsed.len() == 1 {
                if let Some(control) = Self::control_directive(&parsed[0]) {
                    match control {
                        ControlDirective::If(expr) => {
                            let end = self.find_matching_block_end(lines, i, BlockKind::If)?;
                            if self.eval_if(expr, line)? != 0 {
                                self.process_lines_pass1(&lines[i + 1..end])?;
                            }
                            i = end + 1;
                            continue;
                        }
                        ControlDirective::Loop(expr) => {
                            let end = self.find_matching_block_end(lines, i, BlockKind::Loop)?;
                            let count = self.eval_expr(expr)
                                .map_err(|e| e.ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)))?;
                            if count < 0 {
                                return Err(AsmError::new("Loop count must be non-negative")
                                    .ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)));
                            }
                            if count as usize > MAX_LOOP_ITERATIONS {
                                return Err(AsmError::new(format!(
                                    "Loop iteration count exceeded {}",
                                    MAX_LOOP_ITERATIONS
                                )).ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)));
                            }
                            for _ in 0..count as usize {
                                self.process_lines_pass1(&lines[i + 1..end])?;
                            }
                            i = end + 1;
                            continue;
                        }
                        ControlDirective::Optional => {
                            let end = self.find_matching_block_end(lines, i, BlockKind::Optional)?;
                            match self.resolve_optional_block(lines, i + 1, end)? {
                                OptionalAction::Skip => {}
                                OptionalAction::IncludeHere => {
                                    self.process_lines_pass1(&lines[i + 1..end])?;
                                }
                                OptionalAction::IncludeInSection(name) => {
                                    let saved = self.enter_optional_section(&name);
                                    self.process_lines_pass1(&lines[i + 1..end])?;
                                    self.leave_optional_section(saved);
                                }
                            }
                            i = end + 1;
                            continue;
                        }
                        ControlDirective::Pack => {
                            let end = self.find_matching_block_end(lines, i, BlockKind::Pack)?;
                            let pack_lines = if self.output_format == OutputFormat::Obj {
                                &lines[i..=end]
                            } else {
                                lines
                            };
                            self.ensure_pack_laid_out(pack_lines)
                                .map_err(|e| e.ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)))?;
                            i = end + 1;
                            continue;
                        }
                        ControlDirective::EndIf => {
                            return Err(AsmError::new("Unexpected .endif without matching .if")
                                .ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)));
                        }
                        ControlDirective::EndLoop => {
                            return Err(AsmError::new("Unexpected .endloop without matching .loop")
                                .ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)));
                        }
                        ControlDirective::EndOptional => {
                            return Err(AsmError::new("Unexpected .endopt without matching .opt")
                                .ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)));
                        }
                        ControlDirective::EndPack => {
                            return Err(AsmError::new("Unexpected .endpack without matching .pack")
                                .ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)));
                        }
                        ControlDirective::Struct { name, extends } => {
                            let end = self.find_matching_block_end(lines, i, BlockKind::Struct)?;
                            self.process_struct_body_pass1(&lines[i + 1..end], name.to_string(), extends.cloned(), line)
                                .map_err(|e| e.ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)))?;
                            i = end + 1;
                            continue;
                        }
                        ControlDirective::EndStruct => {
                            return Err(AsmError::new("Unexpected .endstruct without matching .struct")
                                .ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)));
                        }
                    }
                }
            }

            self.process_parsed_line_pass1(line, &parsed)
                .map_err(|e| e.ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)))?;
            i += 1;
        }
        Ok(())
    }

    fn process_parsed_line_pass1(&mut self, line: &SourceLine, parsed: &[ParsedLine]) -> AsmResult<()> {
        // Inside a `.struct` body only field declarations (and the whitelisted
        // preprocessor directives) are accepted.
        if self.struct_builder.is_some() {
            return self.process_struct_body_line(line, parsed);
        }
        // Capture the scope in effect before any Label on this line changes it.
        // This lets a ConstDef on the same line as a label resolve @locals that
        // were defined in the scope that just ended.
        // e.g.  label: = @local_in_previous_scope
        let pre_label_scope = self.symbols.current_scope();

        // The label a struct instance declaration attaches to (same line).
        let mut line_label: Option<(String, bool)> = None;

        for item in parsed {
            match item {
                ParsedLine::Empty => {}
                ParsedLine::Label(name) => {
                    self.define_label_here(name, line.diag_file(), line.diag_line())?;
                    line_label = Some((name.clone(), false));
                }
                ParsedLine::LocalLabel(name) => {
                    self.define_local_label_here(name, line.diag_file(), line.diag_line())?;
                    line_label = Some((name.clone(), true));
                }
                ParsedLine::StructInstance { struct_name, count, init } => {
                    let label = Self::struct_instance_label(line_label.as_ref(), init.is_some())
                        .map_err(|e| e.ensure_location(line.diag_file(), line.diag_line()))?;
                    self.process_struct_instance_pass1(label, struct_name, count.as_ref(), init.as_ref(), line)
                        .map_err(|e| e.ensure_location(line.diag_file(), line.diag_line()))?;
                }
                ParsedLine::FieldDecl(_) => {
                    return Err(AsmError::new(
                        "A field declaration is only allowed inside a .struct body",
                    )
                    .ensure_location(line.diag_file(), line.diag_line()));
                }
                ParsedLine::ConstDef { name, is_local, expr } => {
                    // Global symbols defined inside a macro body are namespaced
                    // per invocation so they cannot collide across expansions.
                    let def_name = self.symbols.scoped_global_name(name);
                    if self.output_format == OutputFormat::Obj && !*is_local {
                        // Object mode: evaluate the alias relocatably already in
                        // pass 1 so a section-relative RHS (`foo = label + 1`)
                        // records its section affiliation immediately. Otherwise
                        // a reference appearing *earlier* in the file than the
                        // alias definition would be encoded in pass 2 before the
                        // section is known and get baked as an absolute address
                        // instead of a relocation.
                        let active = self.obj.active;
                        let rv = {
                            let symbols = &self.symbols;
                            let pc = self.pc;
                            eval_expr_reloc(expr, &|sym, is_local_sym| {
                                let info = if is_local_sym {
                                    symbols.get_local_info(sym)
                                        .or_else(|| symbols.get_local_info_in_scope(sym, pre_label_scope))
                                } else {
                                    symbols.get_global_info(sym)
                                };
                                match info {
                                    Some(i) => {
                                        if let Some(sec) = i.section {
                                            SymValue::Section { index: sec, offset: i.value.unwrap_or(0) }
                                        } else if let Some(v) = i.value {
                                            SymValue::Absolute(v)
                                        } else {
                                            SymValue::Undefined
                                        }
                                    }
                                    None => SymValue::Undefined,
                                }
                            }, pc, active)
                        };
                        match rv {
                            Ok(rv) if self.symbols.is_mutable(name) => {
                                self.symbols.update_variable(name, rv.addend)?;
                            }
                            Ok(rv) => match &rv.target {
                                Some(crate::object::section::RelocTarget::Section(sec)) => {
                                    self.symbols.define_constant_in_section(&def_name, rv.addend, *sec, line.diag_file(), line.diag_line())?;
                                }
                                None => {
                                    self.symbols.define_constant(&def_name, rv.addend, line.diag_file(), line.diag_line())?;
                                }
                                Some(crate::object::section::RelocTarget::Symbol(_))
                                | Some(crate::object::section::RelocTarget::ExtraSection(_)) => {
                                    // RHS references a symbol not yet defined
                                    // (forward reference / external). Defer and
                                    // retry after pass 1.
                                    self.symbols.define_constant_deferred(&def_name, expr.clone(), line.diag_file(), line.diag_line())?;
                                }
                            },
                            Err(_) => {
                                self.symbols.define_constant_deferred(&def_name, expr.clone(), line.diag_file(), line.diag_line())?;
                            }
                        }
                    } else {
                        // ROM mode or local constant: plain evaluation, defer on
                        // forward reference. The resolver checks globals, the
                        // current scope, and also the pre-label scope so that
                        // `lbl: = @local` works when @local was defined in the
                        // scope that ended at `lbl:`.
                        let resolver = |sym: &str| -> Option<i64> {
                            self.symbols.resolve(sym)
                                .or_else(|| self.symbols.resolve_local(sym))
                                .or_else(|| self.symbols.resolve_local_in_scope(sym, pre_label_scope))
                        };
                        match eval_expr(expr, &resolver, self.pc) {
                            Ok(val) => {
                                if *is_local {
                                    self.symbols.define_local_constant(name, val, line.diag_file(), line.diag_line())?;
                                } else if self.symbols.is_mutable(name) {
                                    self.symbols.update_variable(name, val)?;
                                } else {
                                    self.symbols.define_constant(&def_name, val, line.diag_file(), line.diag_line())?;
                                }
                            }
                            Err(_) => {
                                // Defer evaluation
                                if !*is_local {
                                    self.symbols.define_constant_deferred(&def_name, expr.clone(), line.diag_file(), line.diag_line())?;
                                }
                            }
                        }
                    }
                    }
                ParsedLine::VarDef { name, expr } => {
                    let resolver = |sym: &str| -> Option<i64> {
                        self.symbols.resolve(sym)
                    };
                    if let Ok(val) = eval_expr(expr, &resolver, self.pc) {
                        let def_name = self.symbols.scoped_global_name(name);
                        self.symbols.define_variable(&def_name, val, line.diag_file(), line.diag_line())?;
                    }
                }
                ParsedLine::Instruction { mnemonic, operands, .. } => {
                    let size = self.instruction_size(mnemonic, operands)?;
                    self.advance_pc(size as u16);
                }
                ParsedLine::Directive(dir) => {
                    self.process_directive_pass1(dir, line)?;
                }
            }
        }
        Ok(())
    }

    fn process_directive_pass1(&mut self, dir: &Directive, line: &SourceLine) -> AsmResult<()> {
        let file = line.diag_file();
        let line_num = line.diag_line();
        match dir {
            Directive::Org(expr) => {
                if self.output_format == OutputFormat::Obj {
                    return Err(AsmError::new(
                        "absolute .org is not allowed in object mode; the linker chooses addresses",
                    ));
                }
                let val = self.eval_expr(expr)?;
                self.pc = val as u16;
            }
            Directive::Align(expr) => {
                let alignment = self.eval_expr(expr)? as u16;
                if alignment > 0 {
                    let mask = alignment - 1;
                    if self.pc & mask != 0 {
                        let target = (self.pc | mask).wrapping_add(1);
                        self.advance_pc(target.wrapping_sub(self.pc));
                    }
                    if self.output_format == OutputFormat::Obj {
                        self.obj.sections[self.obj.active].set_align(alignment as u32);
                        self.pending_align = alignment as u32;
                    }
                }
            }
            Directive::Storage { length, filler: _ } => {
                let len = self.eval_expr(length)? as u16;
                self.advance_pc(len);
            }
            Directive::Byte(exprs) => {
                self.advance_pc(exprs.len() as u16);
            }
            Directive::Word(exprs) => {
                self.advance_pc((exprs.len() * 2) as u16);
            }
            Directive::Dword(exprs) => {
                self.advance_pc((exprs.len() * 4) as u16);
            }
            Directive::Text(items) => {
                let byte_count = self.text_byte_count(items);
                self.advance_pc(byte_count as u16);
            }
            Directive::Section(name) => {
                self.switch_section(name);
            }
            Directive::Globl(names) => self.apply_binding(names, BindingKind::Global),
            Directive::GloblAll => { if self.output_format == OutputFormat::Obj { self.obj.glob_all = true; } }
            Directive::Weak(names) => self.apply_binding(names, BindingKind::Weak),
            Directive::Local(names) => self.apply_binding(names, BindingKind::Local),
            Directive::Encoding { enc_type, case } => {
                if let Some(et) = EncodingType::from_str(enc_type) {
                    self.encoding.encoding_type = et;
                }
                if let Some(c) = case {
                    if let Some(ec) = EncodingCase::from_str(c) {
                        self.encoding.case = ec;
                    }
                }
            }
            Directive::Setting(pairs) => {
                for (key, val) in pairs {
                    if key.eq_ignore_ascii_case("optional") {
                        self.apply_optional_setting(val);
                    } else if key.eq_ignore_ascii_case("force_once") {
                        self.settings.force_once |= !val.eq_ignore_ascii_case("false");
                    }
                }
            }
            Directive::If(_) | Directive::EndIf | Directive::Loop(_) | Directive::EndLoop => {
            }
            Directive::Optional | Directive::EndOptional => {
            }
            Directive::Pack(_) | Directive::EndPack => {
            }
            Directive::StructDef { .. } | Directive::EndStruct => {
                // Block directives are intercepted at the control-flow level;
                // sharing the line with a label is not supported.
                return Err(AsmError::new(
                    ".struct/.endstruct must be the only statement on their line",
                ));
            }
            Directive::IncBin { path, offset, length } => {
                // For pass 1 we need to know the size
                let resolved = self.resolve_directive_file(path, line)?;
                let file_len = std::fs::metadata(&resolved)
                    .map_err(|e| self.directive_io_error("Cannot read", path, &resolved, &e, line))?
                    .len() as usize;
                let off = offset.as_ref().map(|e| self.eval_expr(e).unwrap_or(0) as usize).unwrap_or(0);
                let len = length.as_ref().map(|e| self.eval_expr(e).unwrap_or(0) as usize).unwrap_or(file_len - off);
                self.advance_pc(len as u16);
            }
            Directive::FileSize { name, path } => {
                let resolved = self.resolve_directive_file(path, line)?;
                let size = std::fs::metadata(&resolved)
                    .map_err(|e| self.directive_io_error("Cannot stat", path, &resolved, &e, line))?
                    .len() as i64;
                if !name.is_empty() {
                    let def_name = self.symbols.scoped_global_name(name);
                    self.symbols.define_constant(&def_name, size, file, line_num)?;
                }
            }
            Directive::Include(_) => {
                // Should have been expanded already
            }
            Directive::MacroDef { .. } | Directive::EndMacro => {
                // Should have been collected already
            }
            Directive::Print(_) | Directive::Error(_) => {
                // Only processed in pass 2
            }
        }
        Ok(())
    }

    fn pass2(&mut self, lines: &[SourceLine]) -> AsmResult<()> {
        self.process_lines_pass2(lines)
    }

    fn process_lines_pass2(&mut self, lines: &[SourceLine]) -> AsmResult<()> {
        let mut i = 0;
        while i < lines.len() {
            let line = &lines[i];

            let pc_before = self.pc;
            let wc_before = self.output.write_count();

            match parse_macro_invocation(&line.text, &self.symbols) {
                MacroInvocationResult::KnownMacro(macro_name, args) => {
                    // Define a label sharing the line with the macro call, at
                    // the start of the expansion (mirrors pass 1).
                    self.define_leading_label(line)?;
                    let macro_start_pc = self.pc;
                    self.expand_macro_pass2(line, &macro_name, &args)
                        .map_err(|e| e.ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)))?;
                    self.listing_data.push(ListingLine {
                        file: line.file.clone(),
                        line_num: line.line_num,
                        text: line.text.clone(),
                        addr: macro_start_pc,
                        byte_count: 0,
                        macro_expansion: line.macro_context.is_some(),
                    });
                    i += 1;
                    continue;
                }
                MacroInvocationResult::UndefinedMacro(name) => {
                    // A struct instance initializer (`name(f=v, ...)`) parses
                    // like a macro invocation; when the name is a defined
                    // struct, fall through to the normal parse path.
                    if self.symbols.get_struct(&name).is_none() {
                        return Err(AsmError::new(format!(
                            "Undefined macro or struct '{}'. Use '.macro {} (...) .endmacro' or '.struct {} ... .ends' to define it first.",
                            name, name, name
                        ))
                        .ensure_location(line.diag_file(), line.diag_line()));
                    }
                }
                MacroInvocationResult::NotAMacroCall => {}
            }

            let tokens = tokenize_line(&line.text, line.diag_file(), line.diag_line())
                .map_err(|e| e.ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)))?;
            if tokens.is_empty() {
                self.listing_data.push(ListingLine {
                    file: line.file.clone(),
                    line_num: line.line_num,
                    text: line.text.clone(),
                    addr: pc_before,
                    byte_count: 0,
                    macro_expansion: line.macro_context.is_some(),
                });
                i += 1;
                continue;
            }

            let tokens = self
                .expand_struct_indexing(&tokens)
                .map_err(|e| e.ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)))?;

            let parsed = parser::parse_line(&tokens, self.cpu_mode)
                .map_err(|e| e.ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)))?;
            if parsed.len() == 1 {
                if let Some(control) = Self::control_directive(&parsed[0]) {
                    match control {
                        ControlDirective::If(expr) => {
                            let end = self.find_matching_block_end(lines, i, BlockKind::If)?;
                            self.listing_data.push(ListingLine {
                                file: line.file.clone(),
                                line_num: line.line_num,
                                text: line.text.clone(),
                                addr: self.pc,
                                byte_count: 0,
                                macro_expansion: line.macro_context.is_some(),
                            });
                            if self.eval_if(expr, line)? != 0 {
                                self.process_lines_pass2(&lines[i + 1..end])?;
                            }
                            // Record the closing .endif
                            let end_line = &lines[end];
                            self.listing_data.push(ListingLine {
                                file: end_line.file.clone(),
                                line_num: end_line.line_num,
                                text: end_line.text.clone(),
                                addr: self.pc,
                                byte_count: 0,
                                macro_expansion: end_line.macro_context.is_some(),
                            });
                            i = end + 1;
                            continue;
                        }
                        ControlDirective::Loop(expr) => {
                            let end = self.find_matching_block_end(lines, i, BlockKind::Loop)?;
                            let count = self.eval_expr(expr)
                                .map_err(|e| e.ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)))?;
                            if count < 0 {
                                return Err(AsmError::new("Loop count must be non-negative")
                                    .ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)));
                            }
                            if count as usize > MAX_LOOP_ITERATIONS {
                                return Err(AsmError::new(format!(
                                    "Loop iteration count exceeded {}",
                                    MAX_LOOP_ITERATIONS
                                )).ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)));
                            }
                            self.listing_data.push(ListingLine {
                                file: line.file.clone(),
                                line_num: line.line_num,
                                text: line.text.clone(),
                                addr: self.pc,
                                byte_count: 0,
                                macro_expansion: line.macro_context.is_some(),
                            });
                            for iteration in 0..count as usize {
                                let mut body = lines[i + 1..end].to_vec();
                                for body_line in &mut body {
                                    body_line.expansion.push(crate::preprocessor::ExpansionSite {
                                        kind: crate::preprocessor::ExpansionKind::Loop,
                                        name: None,
                                        definition_file: line.diag_file().to_string(),
                                        definition_line: line.diag_line(),
                                        invocation_file: line.diag_file().to_string(),
                                        invocation_line: line.diag_line(),
                                        invocation_column: crate::preprocessor::statement_column(line),
                                        iteration: Some(iteration),
                                    });
                                }
                                self.process_lines_pass2(&body)?;
                            }
                            // Record the closing .endl/.endloop
                            let end_line = &lines[end];
                            self.listing_data.push(ListingLine {
                                file: end_line.file.clone(),
                                line_num: end_line.line_num,
                                text: end_line.text.clone(),
                                addr: self.pc,
                                byte_count: 0,
                                macro_expansion: end_line.macro_context.is_some(),
                            });
                            i = end + 1;
                            continue;
                        }
                        ControlDirective::Optional => {
                            let end = self.find_matching_block_end(lines, i, BlockKind::Optional)?;
                            self.listing_data.push(ListingLine {
                                file: line.file.clone(),
                                line_num: line.line_num,
                                text: line.text.clone(),
                                addr: self.pc,
                                byte_count: 0,
                                macro_expansion: line.macro_context.is_some(),
                            });
                            match self.resolve_optional_block(lines, i + 1, end)? {
                                OptionalAction::Skip => {}
                                OptionalAction::IncludeHere => {
                                    let (section, start) = self.debug_position();
                                    self.process_lines_pass2(&lines[i + 1..end])?;
                                    self.record_function_region(section, start);
                                }
                                OptionalAction::IncludeInSection(name) => {
                                    let saved = self.enter_optional_section(&name);
                                    let (section, start) = self.debug_position();
                                    self.process_lines_pass2(&lines[i + 1..end])?;
                                    self.record_function_region(section, start);
                                    self.leave_optional_section(saved);
                                }
                            }
                            // Record the closing .endoptional
                            let end_line = &lines[end];
                            self.listing_data.push(ListingLine {
                                file: end_line.file.clone(),
                                line_num: end_line.line_num,
                                text: end_line.text.clone(),
                                addr: self.pc,
                                byte_count: 0,
                                macro_expansion: end_line.macro_context.is_some(),
                            });
                            i = end + 1;
                            continue;
                        }
                        ControlDirective::Pack => {
                            let end = self.find_matching_block_end(lines, i, BlockKind::Pack)?;
                            let pack_lines = if self.output_format == OutputFormat::Obj {
                                &lines[i..=end]
                            } else {
                                lines
                            };
                            self.ensure_pack_laid_out(pack_lines)
                                .map_err(|e| e.ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)))?;
                            // Record the .pack and .endpack lines in the listing.
                            self.listing_data.push(ListingLine {
                                file: line.file.clone(),
                                line_num: line.line_num,
                                text: line.text.clone(),
                                addr: self.pc,
                                byte_count: 0,
                                macro_expansion: line.macro_context.is_some(),
                            });
                            let end_line = &lines[end];
                            self.listing_data.push(ListingLine {
                                file: end_line.file.clone(),
                                line_num: end_line.line_num,
                                text: end_line.text.clone(),
                                addr: self.pc,
                                byte_count: 0,
                                macro_expansion: end_line.macro_context.is_some(),
                            });
                            i = end + 1;
                            continue;
                        }
                        ControlDirective::EndIf => {
                            return Err(AsmError::new("Unexpected .endif without matching .if")
                                .ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)));
                        }
                        ControlDirective::EndLoop => {
                            return Err(AsmError::new("Unexpected .endloop without matching .loop")
                                .ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)));
                        }
                        ControlDirective::EndOptional => {
                            return Err(AsmError::new("Unexpected .endopt without matching .opt")
                                .ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)));
                        }
                        ControlDirective::EndPack => {
                            return Err(AsmError::new("Unexpected .endpack without matching .pack")
                                .ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)));
                        }
                        ControlDirective::Struct { .. } => {
                            // The definition was processed and registered in
                            // pass 1; struct bodies emit no bytes, so pass 2
                            // only records the listing rows.
                            let end = self.find_matching_block_end(lines, i, BlockKind::Struct)?;
                            self.listing_data.push(ListingLine {
                                file: line.file.clone(),
                                line_num: line.line_num,
                                text: line.text.clone(),
                                addr: self.pc,
                                byte_count: 0,
                                macro_expansion: line.macro_context.is_some(),
                            });
                            let end_line = &lines[end];
                            self.listing_data.push(ListingLine {
                                file: end_line.file.clone(),
                                line_num: end_line.line_num,
                                text: end_line.text.clone(),
                                addr: self.pc,
                                byte_count: 0,
                                macro_expansion: end_line.macro_context.is_some(),
                            });
                            i = end + 1;
                            continue;
                        }
                        ControlDirective::EndStruct => {
                            return Err(AsmError::new("Unexpected .endstruct without matching .struct")
                                .ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)));
                        }
                    }
                }
            }

            self.process_parsed_line_pass2(line, &parsed, &tokens)
                .map_err(|e| e.ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)))?;
            let byte_count = self.output.write_count() - wc_before;
            self.listing_data.push(ListingLine {
                file: line.file.clone(),
                line_num: line.line_num,
                text: line.text.clone(),
                addr: pc_before,
                byte_count,
                macro_expansion: line.macro_context.is_some(),
            });
            i += 1;
        }
        Ok(())
    }

    fn process_parsed_line_pass2(
        &mut self,
        line: &SourceLine,
        parsed: &[ParsedLine],
        tokens: &[LocatedToken],
    ) -> AsmResult<()> {
        // Struct bodies are skipped in pass 2 (the definition was registered
        // in pass 1 and emits no bytes).
        if self.struct_builder.is_some() {
            return Ok(());
        }
        // Capture scope before any Label on this line changes it (see pass1 comment).
        let pre_label_scope = self.symbols.current_scope();

        // The label a struct instance declaration attaches to (same line).
        let mut line_label: Option<(String, bool)> = None;

        for item in parsed {
            match item {
                ParsedLine::Empty => {}
                ParsedLine::Label(name) => {
                    self.define_label_here(name, line.diag_file(), line.diag_line())?;
                    line_label = Some((name.clone(), false));
                }
                ParsedLine::LocalLabel(name) => {
                    self.define_local_label_here(name, line.diag_file(), line.diag_line())?;
                    line_label = Some((name.clone(), true));
                }
                ParsedLine::StructInstance { struct_name, count, init } => {
                    let label = Self::struct_instance_label(line_label.as_ref(), init.is_some())
                        .map_err(|e| e.ensure_location(line.diag_file(), line.diag_line()))?;
                    let kind = if init.is_some() { EmissionKind::Data } else { EmissionKind::Storage };
                    let (section, offset_or_address) = self.debug_position();
                    self.process_struct_instance_pass2(label, struct_name, count.as_ref(), init.as_ref(), line)
                        .map_err(|e| e.ensure_location(line.diag_file(), line.diag_line()))?;
                    self.record_debug_row(
                        line,
                        section,
                        offset_or_address,
                        line.column_offset as u32 + tokens.first().map(|token| token.loc.col as u32).unwrap_or(0),
                        false,
                        kind,
                    );
                }
                ParsedLine::FieldDecl(_) => {
                    return Err(AsmError::new(
                        "A field declaration is only allowed inside a .struct body",
                    )
                    .ensure_location(line.diag_file(), line.diag_line()));
                }
                ParsedLine::ConstDef { name, is_local, expr } => {
                    let def_name = self.symbols.scoped_global_name(name);
                    if self.output_format == OutputFormat::Obj && !*is_local {
                        // In object mode use the relocatable evaluator so that
                        // section-relative results (e.g. `foo = bar + 1`) are
                        // recorded with their section affiliation.  Plain
                        // constants (ABS) fall through to define_constant.
                        let active = self.obj.active;
                        let rv = {
                            let symbols = &self.symbols;
                            let pc = self.pc;
                            eval_expr_reloc(expr, &|sym, is_local_sym| {
                                let info = if is_local_sym {
                                    symbols.get_local_info(sym)
                                        .or_else(|| symbols.get_local_info_in_scope(sym, pre_label_scope))
                                } else {
                                    symbols.get_global_info(sym)
                                };
                                match info {
                                    Some(i) => {
                                        if let Some(sec) = i.section {
                                            SymValue::Section { index: sec, offset: i.value.unwrap_or(0) }
                                        } else if let Some(v) = i.value {
                                            SymValue::Absolute(v)
                                        } else {
                                            SymValue::Undefined
                                        }
                                    }
                                    None => SymValue::Undefined,
                                }
                            }, pc, active)?
                        };
                        let val = rv.addend;
                        match &rv.target {
                            Some(crate::object::section::RelocTarget::Section(sec)) => {
                                self.symbols.define_constant_in_section(&def_name, val, *sec, line.diag_file(), line.diag_line())?;
                            }
                            _ => {
                                // Absolute or undefined — fall back to regular constant
                                if self.symbols.is_mutable(name) {
                                    self.symbols.update_variable(name, val)?;
                                } else {
                                    self.symbols.define_constant(&def_name, val, line.diag_file(), line.diag_line())?;
                                }
                            }
                        }
                    } else {
                        // ROM mode or local constant: plain evaluation.
                        let val = {
                            let symbols = &self.symbols;
                            let pc = self.pc;
                            eval_expr(expr, &|sym| {
                                symbols.resolve(sym)
                                    .or_else(|| symbols.resolve_local(sym))
                                    .or_else(|| symbols.resolve_local_in_scope(sym, pre_label_scope))
                            }, pc)?
                        };
                        if *is_local {
                            self.symbols.define_local_constant(name, val, line.diag_file(), line.diag_line())?;
                        } else {
                            if self.symbols.is_mutable(name) {
                                self.symbols.update_variable(name, val)?;
                            } else if self.symbols.exists(name) {
                                self.symbols.define_constant(&def_name, val, line.diag_file(), line.diag_line())?;
                            } else {
                                self.symbols.define_constant(&def_name, val, line.diag_file(), line.diag_line())?;
                            }
                        }
                    }
                }
                ParsedLine::VarDef { name, expr } => {
                    let val = self.eval_expr(expr)?;
                    if self.symbols.exists(name) {
                        let _ = self.symbols.update_variable(name, val);
                    } else {
                        let def_name = self.symbols.scoped_global_name(name);
                        self.symbols.define_variable(&def_name, val, line.diag_file(), line.diag_line())?;
                    }
                }
                ParsedLine::Instruction { mnemonic, operands, expressions } => {
                    let (section, offset_or_address) = self.debug_position();
                    self.emit_instruction(mnemonic, operands, expressions)?;
                    self.record_debug_row(
                        line,
                        section,
                        offset_or_address,
                        line.column_offset as u32 + instruction_column(tokens, mnemonic),
                        true,
                        EmissionKind::Instruction,
                    );
                }
                ParsedLine::Directive(dir) => {
                    let kind = directive_emission_kind(dir);
                    let (section, offset_or_address) = self.debug_position();
                    self.process_directive_pass2(dir, line)?;
                    if let Some(kind) = kind {
                        self.record_debug_row(
                            line,
                            section,
                            offset_or_address,
                            line.column_offset as u32 + tokens.first().map(|token| token.loc.col as u32).unwrap_or(0),
                            false,
                            kind,
                        );
                    }
                }
            }
        }
        Ok(())
    }

    fn record_function_region(&mut self, section: Option<usize>, start: u32) {
        let (end_section, mut end) = self.debug_position();
        if section == end_section {
            if section.is_none() && end < start { end += 0x10000; }
            if end > start {
                self.debug_function_regions.push(DebugFunctionRegion { section, start, end });
            }
        }
    }

    fn debug_position(&self) -> (Option<usize>, u32) {
        let section = (self.output_format == OutputFormat::Obj).then_some(self.obj.active);
        let offset_or_address = match section {
            Some(index) => self.obj.sections[index].size,
            None => self.pc as u32,
        };
        (section, offset_or_address)
    }

    fn record_debug_row(
        &mut self,
        line: &SourceLine,
        section: Option<usize>,
        offset_or_address: u32,
        column: u32,
        is_stmt: bool,
        kind: EmissionKind,
    ) {
        let end = match section {
            Some(index) => self.obj.sections[index].size,
            None => self.pc as u32,
        };
        if end > offset_or_address {
            // Debug file names are rendered from the retained resolved source
            // path, expressed relative to the compilation directory when the
            // file lies inside it. For a macro-expanded row this is the macro
            // body's file, matching `origin`.
            let file = source_display(&line.source_path, self.resolver.compilation_dir());
            self.debug_rows.push(DebugLineRow {
                section,
                offset_or_address,
                byte_len: end - offset_or_address,
                file,
                line_num: line.line_num,
                column,
                is_stmt,
                kind,
                macro_context: line.macro_context.clone(),
                expansion: line.expansion.clone(),
                origin: line.origin.clone(),
            });
        }
    }

    fn expand_macro_pass1(&mut self, line: &SourceLine, macro_name: &str, args: &[String]) -> AsmResult<()> {
        if self.macro_depth >= 32 {
            return Err(AsmError::new("Macro expansion depth exceeded 32 levels"));
        }
        let macro_def = self.symbols.get_macro(macro_name).unwrap().clone();
        let call_idx = self.symbols.macro_call_count() + 1;
        let expanded = expand_macro(&macro_def, args, call_idx, line)?;
        self.symbols.begin_macro_expansion(macro_name);
        self.macro_depth += 1;
        let result = self.process_lines_pass1(&expanded);
        self.macro_depth -= 1;
        self.symbols.end_macro_expansion();
        result
    }

    fn expand_macro_pass2(&mut self, line: &SourceLine, macro_name: &str, args: &[String]) -> AsmResult<()> {
        if self.macro_depth >= 32 {
            return Err(AsmError::new("Macro expansion depth exceeded 32 levels"));
        }
        let macro_def = self.symbols.get_macro(macro_name).unwrap().clone();
        let call_idx = self.symbols.macro_call_count() + 1;
        let expanded = expand_macro(&macro_def, args, call_idx, line)?;
        self.symbols.begin_macro_expansion(macro_name);
        self.macro_depth += 1;
        let result = self.process_lines_pass2(&expanded);
        self.macro_depth -= 1;
        self.symbols.end_macro_expansion();
        result
    }

    fn control_directive<'a>(parsed: &'a ParsedLine) -> Option<ControlDirective<'a>> {
        match parsed {
            ParsedLine::Directive(Directive::If(expr)) => Some(ControlDirective::If(expr)),
            ParsedLine::Directive(Directive::EndIf) => Some(ControlDirective::EndIf),
            ParsedLine::Directive(Directive::Loop(expr)) => Some(ControlDirective::Loop(expr)),
            ParsedLine::Directive(Directive::EndLoop) => Some(ControlDirective::EndLoop),
            ParsedLine::Directive(Directive::Optional) => Some(ControlDirective::Optional),
            ParsedLine::Directive(Directive::EndOptional) => Some(ControlDirective::EndOptional),
            ParsedLine::Directive(Directive::Pack(_)) => Some(ControlDirective::Pack),
            ParsedLine::Directive(Directive::EndPack) => Some(ControlDirective::EndPack),
            ParsedLine::Directive(Directive::StructDef { name, extends }) => {
                Some(ControlDirective::Struct { name, extends: extends.as_ref() })
            }
            ParsedLine::Directive(Directive::EndStruct) => Some(ControlDirective::EndStruct),
            _ => None,
        }
    }

    fn find_matching_block_end(&self, lines: &[SourceLine], start: usize, kind: BlockKind) -> AsmResult<usize> {
        let mut depth = 0usize;
        for (idx, line) in lines.iter().enumerate().skip(start) {
            // A macro invocation can never be a block directive. Skip it so we
            // don't try to parse `FOO()` as an instruction/expression while
            // scanning for the matching block terminator.
            match parse_macro_invocation(&line.text, &self.symbols) {
                MacroInvocationResult::KnownMacro(_, _) | MacroInvocationResult::UndefinedMacro(_) => {
                    continue;
                }
                MacroInvocationResult::NotAMacroCall => {}
            }
            let tokens = tokenize_line(&line.text, line.diag_file(), line.diag_line())
                .map_err(|e| e.ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)))?;
            if tokens.is_empty() {
                continue;
            }
            let parsed = parser::parse_line(&tokens, self.cpu_mode)
                .map_err(|e| e.ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)))?;
            if parsed.len() != 1 {
                continue;
            }
            if let Some(control) = Self::control_directive(&parsed[0]) {
                match (kind, control) {
                    (BlockKind::If, ControlDirective::If(_))
                    | (BlockKind::Loop, ControlDirective::Loop(_))
                    | (BlockKind::Optional, ControlDirective::Optional)
                    | (BlockKind::Pack, ControlDirective::Pack)
                    | (BlockKind::Struct, ControlDirective::Struct { .. }) => {
                        depth += 1;
                    }
                    (BlockKind::If, ControlDirective::EndIf)
                    | (BlockKind::Loop, ControlDirective::EndLoop)
                    | (BlockKind::Optional, ControlDirective::EndOptional)
                    | (BlockKind::Pack, ControlDirective::EndPack)
                    | (BlockKind::Struct, ControlDirective::EndStruct) => {
                        depth -= 1;
                        if depth == 0 {
                            return Ok(idx);
                        }
                    }
                    _ => {}
                }
            }
        }
        Err(AsmError::new(format!("Missing {}", kind.end_directive_name()))
            .ensure_location(&lines[start].file, lines[start].line_num))
    }

    /// The effective strategy for handling `.optional` blocks given the current
    /// settings and output format.
    fn optional_strategy(&self) -> OptionalStrategy {
        if !self.settings.optional_enabled {
            return OptionalStrategy::IncludeAll;
        }
        let want_sections = self
            .settings
            .optional_sections
            .unwrap_or(self.output_format == OutputFormat::Obj);
        if want_sections && self.output_format == OutputFormat::Obj {
            OptionalStrategy::Sections
        } else {
            OptionalStrategy::Prune
        }
    }

    /// Apply a `.setting optional, <val>` value. Accepts `true`/`false`,
    /// `prune`/`sections`, and `disabled`.
    fn apply_optional_setting(&mut self, val: &str) {
        if val.eq_ignore_ascii_case("false") || val.eq_ignore_ascii_case("disabled") {
            self.settings.optional_enabled = false;
        } else if val.eq_ignore_ascii_case("prune") {
            self.settings.optional_enabled = true;
            self.settings.optional_sections = Some(false);
        } else if val.eq_ignore_ascii_case("sections") {
            self.settings.optional_enabled = true;
            self.settings.optional_sections = Some(true);
        } else {
            // `true` and any other value enable pruning with the format default.
            self.settings.optional_enabled = true;
        }
    }

    /// Decide how to handle the `.optional` block covering
    /// `lines[block_start..block_end]`. `block_start` is the index just after
    /// the `.optional` directive (so `block_start - 1` is the directive line).
    fn resolve_optional_block(
        &self,
        lines: &[SourceLine],
        block_start: usize,
        block_end: usize,
    ) -> AsmResult<OptionalAction> {
        let block = &lines[block_start..block_end];
        let defined = self.collect_optional_block_symbols(block)?;
        if defined.is_empty() {
            let loc = &lines[block_start.saturating_sub(1)];
            return Err(AsmError::new(
                "an .optional/.function block must define at least one label or constant"
                    .to_string(),
            )
            .ensure_location(&loc.file, loc.line_num));
        }

        match self.optional_strategy() {
            OptionalStrategy::IncludeAll => Ok(OptionalAction::IncludeHere),
            OptionalStrategy::Prune => {
                if self.optional_block_referenced(lines, block_start, block_end, &defined)? {
                    Ok(OptionalAction::IncludeHere)
                } else {
                    Ok(OptionalAction::Skip)
                }
            }
            OptionalStrategy::Sections => {
                match self.optional_block_section_label(lines, block_start, block_end)? {
                    Some(label) => {
                        let prefix = match self.optional_block_class(block)? {
                            OptionalBlockClass::Code => ".text.",
                            OptionalBlockClass::Data => ".data.",
                            OptionalBlockClass::Bss => ".bss.",
                        };
                        Ok(OptionalAction::IncludeInSection(format!("{prefix}{label}")))
                    }
                    None => Ok(OptionalAction::IncludeHere),
                }
            }
        }
    }

    /// Returns true if any symbol defined in the block is referenced by a line
    /// outside the block (the assemble-time pruning test).
    fn optional_block_referenced(
        &self,
        lines: &[SourceLine],
        block_start: usize,
        block_end: usize,
        defined: &[String],
    ) -> AsmResult<bool> {
        for (idx, line) in lines.iter().enumerate() {
            if idx >= block_start && idx < block_end {
                continue;
            }
            let tokens = tokenize_line(&line.text, line.diag_file(), line.diag_line())?;
            if tokens.is_empty() {
                continue;
            }
            for token in &tokens {
                if let crate::lexer::Token::Identifier(name) = &token.value {
                    if defined.iter().any(|defined_name| defined_name == name) {
                        return Ok(true);
                    }
                }
            }
        }

        Ok(false)
    }

    /// The label used to name the block's dedicated section in `sections` mode.
    /// This is the first label *defined in the block* that is *referenced from
    /// outside* the block (the label that keeps the block alive). If no defined
    /// label is referenced externally, falls back to the first defined label.
    fn optional_block_section_label(
        &self,
        lines: &[SourceLine],
        block_start: usize,
        block_end: usize,
    ) -> AsmResult<Option<String>> {
        // Labels defined in the block, in definition order.
        let mut defined_labels = Vec::new();
        for line in &lines[block_start..block_end] {
            // A macro invocation never reaches the parser, but a label sharing
            // its line still defines a symbol inside the block.
            match parse_macro_invocation(&line.text, &self.symbols) {
                MacroInvocationResult::KnownMacro(_, _) | MacroInvocationResult::UndefinedMacro(_) => {
                    if let Some(label) = split_leading_label(line.text.trim_start()) {
                        if !label.name.is_empty() {
                            defined_labels.push(label.name.to_string());
                        }
                    }
                    continue;
                }
                MacroInvocationResult::NotAMacroCall => {}
            }
            let tokens = tokenize_line(&line.text, line.diag_file(), line.diag_line())?;
            if tokens.is_empty() {
                continue;
            }
            let parsed = parser::parse_line(&tokens, self.cpu_mode)?;
            for item in parsed {
                if let ParsedLine::Label(name) = item {
                    defined_labels.push(name);
                }
            }
        }
        if defined_labels.is_empty() {
            return Ok(None);
        }

        // Identifiers referenced by lines outside the block.
        let mut referenced: std::collections::HashSet<String> = std::collections::HashSet::new();
        for (idx, line) in lines.iter().enumerate() {
            if idx >= block_start && idx < block_end {
                continue;
            }
            let tokens = tokenize_line(&line.text, line.diag_file(), line.diag_line())?;
            for token in &tokens {
                if let crate::lexer::Token::Identifier(name) = &token.value {
                    referenced.insert(name.clone());
                }
            }
        }

        // First defined label referenced externally; fall back to the first
        // defined label if none are referenced.
        let chosen = defined_labels
            .iter()
            .find(|name| referenced.contains(name.as_str()))
            .cloned()
            .unwrap_or_else(|| defined_labels[0].clone());
        Ok(Some(chosen))
    }

    /// Returns true if the block contains any instruction (or macro invocation,
    /// which expands to instructions), meaning it belongs in a `.text.*`
    /// section rather than a data `.data.*` section.
    fn optional_block_class(&self, lines: &[SourceLine]) -> AsmResult<OptionalBlockClass> {
        let mut has_initialized_data = false;
        let mut has_storage = false;
        for line in lines {
            // A macro invocation expands to instructions: treat as code.
            match parse_macro_invocation(&line.text, &self.symbols) {
                MacroInvocationResult::UndefinedMacro(name) if self.symbols.get_struct(&name).is_some() => {}
                MacroInvocationResult::KnownMacro(_, _) | MacroInvocationResult::UndefinedMacro(_) => {
                    return Ok(OptionalBlockClass::Code);
                }
                MacroInvocationResult::NotAMacroCall => {}
            }
            let tokens = tokenize_line(&line.text, line.diag_file(), line.diag_line())?;
            if tokens.is_empty() {
                continue;
            }
            let parsed = parser::parse_line(&tokens, self.cpu_mode)?;
            for item in parsed {
                match item {
                    ParsedLine::Instruction { .. } => return Ok(OptionalBlockClass::Code),
                    ParsedLine::StructInstance { init: Some(_), .. } => has_initialized_data = true,
                    ParsedLine::StructInstance { init: None, .. } => has_storage = true,
                    ParsedLine::Directive(dir) => match dir {
                        // `.storage` without a filler reserves space but emits
                        // no bytes — eligible for `.bss`.
                        Directive::Storage { filler: None, .. } => has_storage = true,
                        // `.storage` with a filler and all other emitting
                        // directives produce initialized bytes — `.data`.
                        Directive::Storage { filler: Some(_), .. }
                        | Directive::Byte(_)
                        | Directive::Word(_)
                        | Directive::Dword(_)
                        | Directive::Text(_)
                        | Directive::IncBin { .. }
                        | Directive::Align(_) => has_initialized_data = true,
                        _ => {}
                    },
                    _ => {}
                }
            }
        }
        if has_initialized_data {
            Ok(OptionalBlockClass::Data)
        } else if has_storage {
            Ok(OptionalBlockClass::Bss)
        } else {
            // Only labels/constants: keep with initialized data semantics.
            Ok(OptionalBlockClass::Data)
        }
    }

    /// Switch to a dedicated section for an `.optional` block, returning the
    /// saved `(active section, pc)` to restore afterwards. Object mode only.
    fn enter_optional_section(&mut self, name: &str) -> (usize, u16) {
        let saved = (self.obj.active, self.pc);
        self.switch_section(name);
        saved
    }

    /// Restore the active section and pc saved by `enter_optional_section`.
    fn leave_optional_section(&mut self, saved: (usize, u16)) {
        let (active, pc) = saved;
        self.obj.active = active;
        self.pc = pc;
    }

    fn collect_optional_block_symbols(&self, lines: &[SourceLine]) -> AsmResult<Vec<String>> {
        let mut names = Vec::new();
        for line in lines {
            // A macro invocation would fail to parse as an instruction, so skip
            // it — but a label sharing its line still defines a symbol here.
            match parse_macro_invocation(&line.text, &self.symbols) {
                MacroInvocationResult::KnownMacro(_, _) | MacroInvocationResult::UndefinedMacro(_) => {
                    if let Some(label) = split_leading_label(line.text.trim_start()) {
                        if !label.name.is_empty() {
                            names.push(label.name.to_string());
                        }
                    }
                    continue;
                }
                MacroInvocationResult::NotAMacroCall => {}
            }
            let tokens = tokenize_line(&line.text, line.diag_file(), line.diag_line())?;
            if tokens.is_empty() {
                continue;
            }
            let parsed = parser::parse_line(&tokens, self.cpu_mode)?;
            for item in parsed {
                match item {
                    ParsedLine::Label(name) => names.push(name),
                    ParsedLine::ConstDef { name, is_local: false, .. } => names.push(name),
                    ParsedLine::VarDef { name, .. } => names.push(name),
                    _ => {}
                }
            }
        }
        Ok(names)
    }

    fn process_directive_pass2(&mut self, dir: &Directive, line: &SourceLine) -> AsmResult<()> {
        let file = line.diag_file();
        let line_num = line.diag_line();
        match dir {
            Directive::Org(expr) => {
                if self.output_format == OutputFormat::Obj {
                    return Err(AsmError::new(
                        "absolute .org is not allowed in object mode; the linker chooses addresses",
                    ));
                }
                let val = self.eval_expr(expr)?;
                self.pc = val as u16;
            }
            Directive::Align(expr) => {
                let alignment = self.eval_expr(expr)? as u16;
                if alignment > 0 {
                    let mask = alignment - 1;
                    if self.pc & mask != 0 {
                        let target = (self.pc | mask).wrapping_add(1);
                        let pad = target.wrapping_sub(self.pc);
                        self.out_reserve(pad, Some(0));
                    }
                    if self.output_format == OutputFormat::Obj {
                        self.obj.sections[self.obj.active].set_align(alignment as u32);
                        self.pending_align = alignment as u32;
                    }
                }
            }
            Directive::Storage { length, filler } => {
                let len = self.eval_expr(length)? as u16;
                let fill = filler.as_ref().map(|e| {
                    Self::check_value_range(self.eval_expr(e)?, 8, ".storage fill byte")
                        .map(|v| v as u8)
                }).transpose()?;
                self.out_reserve(len, fill);
            }
            Directive::Byte(exprs) => {
                for expr in exprs {
                    self.emit_byte_expr(expr)?;
                }
            }
            Directive::Word(exprs) => {
                for expr in exprs {
                    self.emit_word_expr(expr)?;
                }
            }
            Directive::Dword(exprs) => {
                for expr in exprs {
                    self.emit_dword_expr(expr)?;
                }
            }
            Directive::Text(items) => {
                let bytes = self.encode_text_items(items);
                self.out_emit_bytes(&bytes);
            }
            Directive::Section(name) => {
                self.switch_section(name);
            }
            Directive::Globl(names) => self.apply_binding(names, BindingKind::Global),
            Directive::GloblAll => { if self.output_format == OutputFormat::Obj { self.obj.glob_all = true; } }
            Directive::Weak(names) => self.apply_binding(names, BindingKind::Weak),
            Directive::Local(names) => self.apply_binding(names, BindingKind::Local),
            Directive::Encoding { enc_type, case } => {
                if let Some(et) = EncodingType::from_str(enc_type) {
                    self.encoding.encoding_type = et;
                }
                if let Some(c) = case {
                    if let Some(ec) = EncodingCase::from_str(c) {
                        self.encoding.case = ec;
                    }
                }
            }
            Directive::Setting(pairs) => {
                for (key, val) in pairs {
                    if key.eq_ignore_ascii_case("optional") {
                        self.apply_optional_setting(val);
                    } else if key.eq_ignore_ascii_case("force_once") {
                        self.settings.force_once |= !val.eq_ignore_ascii_case("false");
                    }
                }
            }
            Directive::Print(args) if !self.quiet => {
                let mut output = String::new();
                for (i, arg) in args.iter().enumerate() {
                    if i > 0 { output.push(' '); }
                    match arg {
                        PrintArg::Str(s) => output.push_str(s),
                        PrintArg::Expr(expr) => {
                            let val = self.eval_expr(expr)?;
                            output.push_str(&val.to_string());
                        }
                    }
                }
                eprintln!("{}", output);
            }
            Directive::Print(_) => {}
            Directive::Error(args) => {
                let mut output = String::new();
                for (i, arg) in args.iter().enumerate() {
                    if i > 0 { output.push(' '); }
                    match arg {
                        PrintArg::Str(s) => output.push_str(s),
                        PrintArg::Expr(expr) => {
                            let val = self.eval_expr(expr)?;
                            output.push_str(&val.to_string());
                        }
                    }
                }
                return Err(AsmError::new(output)
                    .with_location(SourceLocation {
                        file: file.to_string(),
                        line: line_num,
                        col: 1,
                    }));
            }
            Directive::IncBin { path, offset, length } => {
                let resolved = self.resolve_directive_file(path, line)?;
                let data = std::fs::read(&resolved)
                    .map_err(|e| self.directive_io_error("Cannot read", path, &resolved, &e, line))?;
                let off = offset.as_ref().map(|e| self.eval_expr(e).unwrap_or(0) as usize).unwrap_or(0);
                let len = length.as_ref().map(|e| self.eval_expr(e).unwrap_or(0) as usize).unwrap_or(data.len() - off);
                let slice = &data[off..off + len];
                let bytes: Vec<u8> = slice.to_vec();
                self.out_emit_bytes(&bytes);
            }
            Directive::FileSize { name, path } => {
                let resolved = self.resolve_directive_file(path, line)?;
                let size = std::fs::metadata(&resolved)
                    .map_err(|e| self.directive_io_error("Cannot stat", path, &resolved, &e, line))?
                    .len() as i64;
                if !name.is_empty() {
                    if self.symbols.exists(name) {
                        let _ = self.symbols.update_variable(name, size);
                    } else {
                        let def_name = self.symbols.scoped_global_name(name);
                        self.symbols.define_constant(&def_name, size, file, line_num)?;
                    }
                }
            }
            Directive::If(_) | Directive::EndIf | Directive::Loop(_) | Directive::EndLoop => {}
            Directive::Optional | Directive::EndOptional => {}
            Directive::Pack(_) | Directive::EndPack => {}
            Directive::StructDef { .. } | Directive::EndStruct => {
                return Err(AsmError::new(
                    ".struct/.endstruct must be the only statement on their line",
                ));
            }
            Directive::Include(_) | Directive::MacroDef { .. } | Directive::EndMacro => {}
        }
        Ok(())
    }

    fn emit_instruction(&mut self, mnemonic: &str, operands: &[ParsedOperand], expressions: &[Expr]) -> AsmResult<()> {
        // RST embeds a vector in the opcode rather than an immediate byte.
        // Resolve expressions here, after forward references have been defined.
        if mnemonic.eq_ignore_ascii_case("RST") {
            if operands.len() != 1 || expressions.len() != 1 {
                return Err(AsmError::new("RST requires one vector expression (0-7)"));
            }
            let value = if self.output_format == OutputFormat::Obj {
                self.eval_reloc(&expressions[0])?.require_constant()?
            } else {
                self.eval_expr(&expressions[0])?
            };
            if !(0..=7).contains(&value) {
                return Err(AsmError::new(format!("RST vector {} out of range: expected 0-7", value)));
            }
            let encoded = encode_instruction(mnemonic, &[ParsedOperand::RstNum(value as u8)], self.cpu_mode)?;
            self.out_emit_bytes(&encoded.bytes);
            return Ok(());
        }
        let mut encoded = encode_instruction(mnemonic, operands, self.cpu_mode)?;

        // Validate that any instruction requiring an immediate has exactly the right
        // operands: `prefix_operands` register/regpair operands followed by exactly
        // one expression-typed operand (Imm8, Imm16, or Mem16).
        // This catches both missing operands (`cpi`) and stray register operands
        // that produce no expression (`cpi a`, `cpi a, 10`).
        // Validate operand count and types for i8080 immediate instructions.
        // Skipped in Z80 mode because the Z80 encoder remaps multi-operand Z80
        // forms (e.g. `LD HL, (nn)` → LHLD) before arriving here, making the
        // parser operand count inconsistent with prefix_operands.
        if self.cpu_mode == CpuMode::I8080 && (encoded.has_imm8 || encoded.has_imm16) {
            let expected_total = encoded.prefix_operands + 1;
            if operands.len() != expected_total {
                return Err(AsmError::new(format!(
                    "'{}': expected {} operand(s), found {}",
                    mnemonic, expected_total, operands.len()
                )));
            }
            let imm_op = &operands[encoded.prefix_operands];
            if !matches!(imm_op, ParsedOperand::Imm8 | ParsedOperand::Imm16 | ParsedOperand::Mem16) {
                return Err(AsmError::new(format!(
                    "'{}': operand {} must be an immediate expression, not a register or register pair",
                    mnemonic, encoded.prefix_operands + 1
                )));
            }
        }

        if self.output_format == OutputFormat::Obj {
            let active = self.obj.active;
            let base = self.obj.sections[active].size; // offset of the opcode
            let mut expr_idx = 0;
            if encoded.has_imm8 && expr_idx < expressions.len() {
                let rv = self.eval_reloc(&expressions[expr_idx])?;
                if let Some(target) = rv.target.clone() {
                    let kind = Self::byte_reloc_kind(rv.byte_op);
                    self.obj.sections[active].add_reloc(Reloc {
                        offset: base + 1,
                        kind,
                        target,
                        addend: rv.addend,
                    });
                } else {
                    encoded.bytes[1] = Self::check_imm8_range(rv.require_constant()?, mnemonic)?;
                }
                expr_idx += 1;
            }
            if encoded.has_imm16 && expr_idx < expressions.len() {
                let rv = self.eval_reloc(&expressions[expr_idx])?;
                if let Some(target) = rv.target.clone() {
                    let kind = match rv.byte_op {
                        ByteOp::Lo => RelocKind::Lo8,
                        ByteOp::Hi => RelocKind::Hi8,
                        ByteOp::None => RelocKind::Abs16,
                    };
                    self.obj.sections[active].add_reloc(Reloc {
                        offset: base + 1,
                        kind,
                        target,
                        addend: rv.addend,
                    });
                } else {
                    let val = Self::check_value_range(rv.require_constant()?, 16, mnemonic)? as u16;
                    encoded.bytes[1] = (val & 0xFF) as u8;
                    encoded.bytes[2] = ((val >> 8) & 0xFF) as u8;
                }
            }
            self.out_emit_bytes(&encoded.bytes);
            return Ok(());
        }

        // Fill in immediate values from expressions
        let mut expr_idx = 0;
        if encoded.has_imm8 && expr_idx < expressions.len() {
            let val = Self::check_imm8_range(self.eval_expr(&expressions[expr_idx])?, mnemonic)?;
            encoded.bytes[1] = val;
            expr_idx += 1;
        }
        if encoded.has_imm16 && expr_idx < expressions.len() {
            let val = Self::check_value_range(self.eval_expr(&expressions[expr_idx])?, 16, mnemonic)? as u16;
            encoded.bytes[1] = (val & 0xFF) as u8;
            encoded.bytes[2] = ((val >> 8) & 0xFF) as u8;
        }

        self.output.write_bytes(self.pc, &encoded.bytes);
        self.pc = self.pc.wrapping_add(encoded.size as u16);
        Ok(())
    }

    fn instruction_size(&self, mnemonic: &str, operands: &[ParsedOperand]) -> AsmResult<usize> {
        let encoded = encode_instruction(mnemonic, operands, self.cpu_mode)?;
        Ok(encoded.size)
    }

    /// Instruction byte immediates also accept negative unsigned magnitudes,
    /// encoded modulo 256 (for example, -225 becomes 31).
    fn check_imm8_range(value: i64, context: &str) -> AsmResult<u8> {
        if !(-255..=255).contains(&value) {
            return Err(AsmError::new(format!(
                "{}: value {} out of range for 8 bits: expected [-255, 255]",
                context, value,
            )));
        }
        Ok(value as u8)
    }

    /// Accept signed or unsigned values representable in the destination width.
    /// Used for operands whose destination requires a range check.
    fn check_value_range(value: i64, bits: u32, context: &str) -> AsmResult<i64> {
        let min = -(1i64 << (bits - 1));
        let max = (1i64 << bits) - 1;
        if !(min..=max).contains(&value) {
            return Err(AsmError::new(format!(
                "{}: value {} out of range for {} bits: expected [{}, {}]",
                context, value, bits, min, max,
            )));
        }
        Ok(value)
    }

    /// Choose the relocation kind for an 8-bit operand referencing a
    /// relocatable symbol. A bare symbol gets `R_V6C_8`, whose linker fixup
    /// verifies the resolved value fits in 8 bits; explicit `<`/`>` select the
    /// low/high byte of a 16-bit address without a range check.
    fn byte_reloc_kind(byte_op: ByteOp) -> RelocKind {
        match byte_op {
            ByteOp::None => RelocKind::Abs8,
            ByteOp::Lo => RelocKind::Lo8,
            ByteOp::Hi => RelocKind::Hi8,
        }
    }

    /// Emit one byte of data from an expression (`.byte`/`DB` element),
    /// generating a relocation in object mode if needed.
    fn emit_byte_expr(&mut self, expr: &Expr) -> AsmResult<()> {
        if self.output_format == OutputFormat::Obj {
            let active = self.obj.active;
            let off = self.obj.sections[active].size;
            let rv = self.eval_reloc(expr)?;
            if let Some(target) = rv.target.clone() {
                let kind = Self::byte_reloc_kind(rv.byte_op);
                self.obj.sections[active].add_reloc(Reloc { offset: off, kind, target, addend: rv.addend });
                self.out_emit_byte(0);
            } else {
                self.out_emit_byte(Self::check_value_range(rv.require_constant()?, 8, ".byte")? as u8);
            }
        } else {
            let val = Self::check_value_range(self.eval_expr(expr)?, 8, ".byte")? as u8;
            self.out_emit_byte(val);
        }
        Ok(())
    }

    /// Emit the low 16 bits of a `.word`/`DW` value, generating an
    /// `R_V6C_16` relocation in object mode if needed.
    fn emit_word_expr(&mut self, expr: &Expr) -> AsmResult<()> {
        let val = if self.output_format == OutputFormat::Obj {
            let active = self.obj.active;
            let off = self.obj.sections[active].size;
            let rv = self.eval_reloc(expr)?;
            if let Some(target) = rv.target.clone() {
                if rv.byte_op != ByteOp::None {
                    return Err(AsmError::new(
                        "byte operation on a 16-bit data word is not supported",
                    ));
                }
                self.obj.sections[active].add_reloc(Reloc {
                    offset: off,
                    kind: RelocKind::Abs16,
                    target,
                    addend: rv.addend,
                });
                0
            } else {
                rv.require_constant()?
            }
        } else {
            self.eval_expr(expr)?
        };
        self.out_emit_bytes(&(val as u16).to_le_bytes());
        Ok(())
    }

    fn eval_expr(&self, expr: &Expr) -> AsmResult<i64> {
        let symbols = &self.symbols;
        eval_expr(expr, &|name| {
            symbols.resolve(name).or_else(|| symbols.resolve_local(name))
        }, self.pc)
    }

    fn eval_if(&self, expr: &Expr, line: &SourceLine) -> AsmResult<i64> {
        let symbols = &self.symbols;
        eval_expr_with_failure(expr, &|name| {
            symbols.resolve(name).or_else(|| symbols.resolve_local(name))
        }, self.pc).map_err(|failure| {
            if let EvalFailure::UndefinedSymbol { name, is_local } = failure {
                let mut macros = line.expansion.iter().filter(|site| site.kind == ExpansionKind::Macro);
                if let Some(call) = macros.next() {
                    // Point at the user-facing call, even if the `.if` is in a nested macro.
                    let inner = macros.next_back().unwrap_or(call);
                    let macro_name = inner.name.as_deref().unwrap_or_default();
                    let mut error = self.macro_if_error(macro_name, name, is_local)
                        .ensure_location(&call.invocation_file, call.invocation_line);
                    if inner != call {
                        error = error.ensure_notes(expansion_notes(line));
                    }
                    return error;
                }
            }
            AsmError::from(failure)
                .ensure_location(line.diag_file(), line.diag_line())
                .ensure_notes(expansion_notes(line))
        })
    }

    /// Follow deferred constants in the active macro to name the missing input
    /// rather than the temporary checked by `.if`. Do not reinterpret constants
    /// from other namespaces in this expansion's scope.
    fn macro_if_error(&self, macro_name: &str, name: &str, is_local: bool) -> AsmError {
        let symbols = &self.symbols;
        let mut name = name.to_string();
        let mut is_local = is_local;
        let mut seen = Vec::new();
        loop {
            let undefined = |symbol: &str| {
                AsmError::new(format!("`.if` in `{}` needs `{}`, which is not yet defined", macro_name, symbol))
                    .with_help("define symbols used by the macro’s `.if` before calling it")
            };
            if is_local {
                return undefined(&format!("@{}", name));
            }
            let Some(info) = symbols.get_global_info(&name) else {
                return undefined(&name);
            };
            let key = info.original_name.to_uppercase();
            if seen.contains(&key) {
                return AsmError::new(format!("`.if` in `{}` needs `{}`, which has a circular definition", macro_name, name));
            }
            let unresolved = || AsmError::new(format!("`.if` in `{}` needs `{}`, which is not yet resolved", macro_name, name));
            if seen.len() == 16 || key != symbols.scoped_global_name(&name).to_uppercase() {
                return unresolved();
            }
            let Some(expr) = info.expr else {
                return unresolved();
            };
            let Err(EvalFailure::UndefinedSymbol { name: dependency, is_local: local }) =
                eval_expr_with_failure(&expr, &|symbol| {
                    symbols.resolve(symbol)
                        .or_else(|| symbols.resolve_local_in_scope(symbol, info.scope_id))
                }, self.pc)
            else {
                return unresolved();
            };
            seen.push(key);
            name = dependency.to_string();
            is_local = local;
        }
    }

    /// Evaluate an expression as a relocatable value (object mode).
    fn eval_reloc(&self, expr: &Expr) -> AsmResult<RelocValue> {
        let symbols = &self.symbols;
        let active = self.obj.active;
        eval_expr_reloc(expr, &|name, is_local| {
            let info = if is_local {
                symbols.get_local_info(name)
            } else {
                symbols.get_global_info(name)
            };
            match info {
                Some(i) => {
                    if let Some(sec) = i.section {
                        SymValue::Section { index: sec, offset: i.value.unwrap_or(0) }
                    } else if let Some(v) = i.value {
                        SymValue::Absolute(v)
                    } else {
                        SymValue::Undefined
                    }
                }
                None => SymValue::Undefined,
            }
        }, self.pc, active)
    }

    /// Emit the low 32 bits of a `.dword`/`DD` value. Relocatable values
    /// are not supported (no 32-bit V6C relocation).
    fn emit_dword_expr(&mut self, expr: &Expr) -> AsmResult<()> {
        let val = if self.output_format == OutputFormat::Obj {
            let rv = self.eval_reloc(expr)?;
            rv.require_constant().map_err(|_| AsmError::new(
                "relocatable .dword is not supported (no 32-bit V6C relocation)",
            ))?
        } else {
            self.eval_expr(expr)?
        };
        self.out_emit_bytes(&(val as u32).to_le_bytes());
        Ok(())
    }

    /// Emit a single byte to the active output (ROM image or active section).
    fn out_emit_byte(&mut self, b: u8) {
        self.pending_align = 1;
        match self.output_format {
            OutputFormat::Rom => self.output.write_byte(self.pc, b),
            OutputFormat::Obj => self.obj.sections[self.obj.active].push_byte(b),
        }
        self.pc = self.pc.wrapping_add(1);
    }

    /// Emit a slice of bytes to the active output.
    fn out_emit_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.out_emit_byte(b);
        }
    }

    /// Reserve `len` bytes, optionally filling with a byte. With no filler in
    /// ROM mode the location counter just advances (leaving a gap); in object
    /// mode bytes are always materialized (zeros) for PROGBITS sections.
    fn out_reserve(&mut self, len: u16, fill: Option<u8>) {
        self.pending_align = 1;
        match self.output_format {
            OutputFormat::Rom => {
                if let Some(f) = fill {
                    for _ in 0..len {
                        self.output.write_byte(self.pc, f);
                        self.pc = self.pc.wrapping_add(1);
                    }
                } else {
                    self.pc = self.pc.wrapping_add(len);
                }
            }
            OutputFormat::Obj => {
                let active = self.obj.active;
                if self.obj.sections[active].is_nobits() {
                    self.obj.sections[active].size += len as u32;
                } else {
                    let f = fill.unwrap_or(0);
                    for _ in 0..len {
                        self.obj.sections[active].push_byte(f);
                    }
                }
                self.pc = self.pc.wrapping_add(len);
            }
        }
    }

    /// Define the label that prefixes a statement on the same source line, if
    /// there is one. Only statement forms handled *before* the parser runs need
    /// this — currently macro invocations, whose line is replaced wholesale by
    /// the expansion. Without it the label is silently dropped and every later
    /// reference to it is emitted as an undefined external symbol.
    fn define_leading_label(&mut self, line: &SourceLine) -> AsmResult<()> {
        let Some(label) = split_leading_label(line.text.trim_start()) else {
            return Ok(());
        };
        if label.name.is_empty() {
            return Ok(());
        }
        if label.is_local {
            self.define_local_label_here(label.name, line.diag_file(), line.diag_line())
        } else {
            self.define_label_here(label.name, line.diag_file(), line.diag_line())
        }
    }

    /// Define a global label at the current location, recording the active
    /// section in object mode. Inside a macro expansion the label is stored
    /// under the invocation namespace `MacroName_<call-index>.<name>`.
    fn define_label_here(&mut self, name: &str, file: &str, line: usize) -> AsmResult<()> {
        let name = self.symbols.scoped_global_name(name);
        match self.output_format {
            OutputFormat::Rom => self.symbols.define_label(&name, self.pc, file, line),
            OutputFormat::Obj => {
                self.symbols.define_label_in(&name, self.pc, Some(self.obj.active), file, line)
            }
        }
    }

    /// Define a local label at the current location.
    fn define_local_label_here(&mut self, name: &str, file: &str, line: usize) -> AsmResult<()> {
        match self.output_format {
            OutputFormat::Rom => self.symbols.define_local_label(name, self.pc, file, line),
            OutputFormat::Obj => {
                self.symbols.define_local_label_in(name, self.pc, Some(self.obj.active), file, line)
            }
        }
    }

    // ── Struct definitions, instances and pools ─────────────────────────────

    /// Collect a `.struct` ... `.endstruct` body in pass 1: field declarations
    /// are gathered, then the struct is registered together with its generated
    /// `name.<field>` offset constants and `name.size`.
    fn process_struct_body_pass1(
        &mut self,
        body: &[SourceLine],
        name: String,
        extends: Option<String>,
        open: &SourceLine,
    ) -> AsmResult<()> {
        if self.struct_builder.is_some() {
            return Err(AsmError::new("Nested .struct definitions are not allowed")
                .ensure_location(open.diag_file(), open.diag_line()));
        }
        self.struct_builder = Some(StructBuilder {
            name: name.clone(),
            extends,
            fields: Vec::new(),
            file: open.diag_file().to_string(),
            line: open.diag_line(),
        });
        self.pending_field = None;
        let result = self.process_lines_pass1(body);
        let builder = self.struct_builder.take();
        let dangling_field = self.pending_field.take();
        result?;
        if let Some(pending) = dangling_field {
            let b = builder.as_ref().expect("struct builder active");
            return Err(AsmError::new(format!(
                "Field '{}' has no type; a field line must be 'name: type'",
                pending
            ))
            .ensure_location(&b.file, b.line));
        }
        self.finalize_struct(builder.expect("struct builder active"))
    }

    /// Validate one struct-body line: only field declarations (`name: type`)
    /// plus `.print` / `.error` are accepted here. `.if`/`.loop` blocks are
    /// handled by the control-flow layer before this runs.
    fn process_struct_body_line(&mut self, line: &SourceLine, parsed: &[ParsedLine]) -> AsmResult<()> {
        let location = |e: AsmError| e.ensure_location(line.diag_file(), line.diag_line());
        for item in parsed {
            match item {
                ParsedLine::Empty => {}
                ParsedLine::Label(name) | ParsedLine::LocalLabel(name) => {
                    if let Some(pending) = &self.pending_field {
                        return Err(location(AsmError::new(format!(
                            "Field '{}' has no type; a field line must be 'name: type'",
                            pending
                        ))));
                    }
                    self.pending_field = Some(name.clone());
                }
                ParsedLine::FieldDecl(kind) => {
                    let Some(name) = self.pending_field.take() else {
                        return Err(location(AsmError::new(
                            "A field type must follow a field name: 'name: type'",
                        )));
                    };
                    let key = name.to_uppercase();
                    if key == "SIZE" || key == "END" {
                        return Err(location(AsmError::new(format!(
                            "'{}' is a reserved field name",
                            name
                        ))));
                    }
                    if let Some(builder) = self.struct_builder.as_mut() {
                        builder.fields.push((name, *kind));
                    }
                }
                ParsedLine::Directive(Directive::Error(args)) => {
                    // `.error` is allowed inside a struct body; honor it here
                    // because pass 2 skips struct definitions.
                    let mut output = String::new();
                    for (i, arg) in args.iter().enumerate() {
                        if i > 0 {
                            output.push(' ');
                        }
                        match arg {
                            PrintArg::Str(s) => output.push_str(s),
                            PrintArg::Expr(expr) => {
                                let val = self.eval_expr(expr)?;
                                output.push_str(&val.to_string());
                            }
                        }
                    }
                    return Err(location(AsmError::new(output)));
                }
                ParsedLine::Directive(Directive::Print(args)) => {
                    if !self.quiet {
                        let mut output = String::new();
                        for (i, arg) in args.iter().enumerate() {
                            if i > 0 {
                                output.push(' ');
                            }
                            match arg {
                                PrintArg::Str(s) => output.push_str(s),
                                PrintArg::Expr(expr) => {
                                    let val = self.eval_expr(expr)?;
                                    output.push_str(&val.to_string());
                                }
                            }
                        }
                        eprintln!("{}", output);
                    }
                }
                ParsedLine::Directive(Directive::StructDef { .. }) => {
                    return Err(location(AsmError::new(
                        "Nested .struct definitions are not allowed",
                    )));
                }
                ParsedLine::Directive(Directive::EndStruct) => {
                    return Err(location(AsmError::new(
                        "Unexpected .endstruct inside a struct body",
                    )));
                }
                ParsedLine::Directive(_) => {
                    return Err(location(AsmError::new(
                        "Directives (other than .if/.endif, .loop/.endloop, .print and .error) are not allowed inside a struct body",
                    )));
                }
                ParsedLine::Instruction { .. } => {
                    return Err(location(AsmError::new(
                        "Instructions are not allowed inside a struct body",
                    )));
                }
                ParsedLine::StructInstance { .. } => {
                    return Err(location(AsmError::new(
                        "Struct instances are not allowed inside a struct body",
                    )));
                }
                ParsedLine::ConstDef { .. } | ParsedLine::VarDef { .. } => {
                    return Err(location(AsmError::new(
                        "Only field declarations are allowed inside a struct body",
                    )));
                }
            }
        }
        Ok(())
    }

    /// Compute the flattened field list (parent fields first, offsets final)
    /// and register the struct with its generated constants.
    fn finalize_struct(&mut self, builder: StructBuilder) -> AsmResult<()> {
        let (parent_fields, parent_size, parent_name) = match &builder.extends {
            Some(pname) => {
                let parent = self.symbols.get_struct(pname).ok_or_else(|| {
                    AsmError::new(format!("Unknown parent struct '{}'", pname))
                        .ensure_location(&builder.file, builder.line)
                })?;
                (parent.fields.clone(), parent.size, Some(parent.name.clone()))
            }
            None => (Vec::new(), 0usize, None),
        };
        let mut fields = parent_fields;
        let mut offset = parent_size;
        for (fname, kind) in &builder.fields {
            let fkey = fname.to_uppercase();
            if fields.iter().any(|f| f.name.to_uppercase() == fkey) {
                return Err(AsmError::new(format!(
                    "Duplicate field '{}' in struct '{}'",
                    fname, builder.name
                ))
                .ensure_location(&builder.file, builder.line));
            }
            fields.push(StructField {
                name: fname.clone(),
                offset,
                kind: *kind,
            });
            offset += kind.size();
        }
        let def = StructDef {
            name: builder.name.clone(),
            parent: parent_name,
            fields,
            size: offset,
            file: builder.file.clone(),
            line: builder.line,
        };
        self.symbols.define_struct(def)?;
        // Generated constants: `name.<field>` offsets and `name.size`.
        let def = self.symbols.get_struct(&builder.name).expect("just defined").clone();
        for f in &def.fields {
            let cname = format!("{}.{}", builder.name, f.name);
            self.symbols
                .define_constant(&cname, f.offset as i64, &builder.file, builder.line)?;
        }
        let sname = format!("{}.size", builder.name);
        self.symbols
            .define_constant(&sname, def.size as i64, &builder.file, builder.line)?;
        Ok(())
    }

    /// Resolve a struct instance/pool layout: `(count, total byte size)`.
    fn struct_instance_layout(
        &self,
        struct_name: &str,
        count: Option<&Expr>,
        file: &str,
        line_num: usize,
    ) -> AsmResult<(Option<i64>, u16)> {
        let def_size = self
            .symbols
            .get_struct(struct_name)
            .ok_or_else(|| {
                AsmError::new(format!("Unknown struct '{}'", struct_name))
                    .ensure_location(file, line_num)
            })?
            .size as i64;
        let count_val = match count {
            Some(expr) => {
                let n = self
                    .eval_expr(expr)
                    .map_err(|e| e.ensure_location(file, line_num))?;
                if n <= 0 {
                    return Err(AsmError::new("Struct pool count must be positive")
                        .ensure_location(file, line_num));
                }
                Some(n)
            }
            None => None,
        };
        let total = def_size * count_val.unwrap_or(1);
        if total > 0xFFFF {
            return Err(AsmError::new(format!(
                "Struct instance requires {} bytes, exceeding the 16-bit address space",
                total
            ))
            .ensure_location(file, line_num));
        }
        Ok((count_val, total as u16))
    }

    /// Validate a named initializer list: field names must exist, no
    /// duplicates. Value expressions are evaluated at emission time (pass 2)
    /// so that forward references to labels work.
    fn validate_struct_init(
        &self,
        struct_name: &str,
        fields: &[(String, Expr)],
        file: &str,
        line_num: usize,
    ) -> AsmResult<()> {
        let def = self.symbols.get_struct(struct_name).ok_or_else(|| {
            AsmError::new(format!("Unknown struct '{}'", struct_name)).ensure_location(file, line_num)
        })?;
        let mut seen: Vec<String> = Vec::new();
        for (fname, _) in fields {
            if def.field(fname).is_none() {
                return Err(AsmError::new(format!(
                    "Struct '{}' has no field '{}'",
                    struct_name, fname
                ))
                .ensure_location(file, line_num));
            }
            let key = fname.to_uppercase();
            if seen.contains(&key) {
                return Err(AsmError::new(format!("Field '{}' initialized twice", fname))
                    .ensure_location(file, line_num));
            }
            seen.push(key);
        }
        Ok(())
    }

    fn struct_instance_label(
        label: Option<&(String, bool)>,
        initialized: bool,
    ) -> AsmResult<Option<&str>> {
        match label {
            Some((_, true)) => Err(AsmError::new("Struct instances must use a global label")),
            Some((name, false)) => Ok(Some(name)),
            None if initialized => Ok(None),
            None => Err(AsmError::new(
                "A struct instance declaration requires a label on the same line ('label: name')",
            )),
        }
    }

    fn define_struct_instance_symbols(
        &mut self,
        label: &str,
        struct_name: &str,
        count: Option<i64>,
        total: u16,
        line: &SourceLine,
    ) -> AsmResult<()> {
        let file = line.diag_file();
        let line_num = line.diag_line();
        let scoped = self.symbols.scoped_global_name(label);
        let section = (self.output_format == OutputFormat::Obj).then_some(self.obj.active);
        self.symbols.define_struct_instance(&scoped, struct_name, count, file, line_num)?;
        self.symbols.define_generated_label_in(
            &format!("{}.end", scoped), self.pc.wrapping_add(total), section, file, line_num,
        )?;
        self.symbols.define_constant(&format!("{}.size", scoped), total as i64, file, line_num)
    }

    /// Pass-1 handling of a struct instance/pool declaration: register the
    /// instance metadata, define the auto `label.end` symbol, and advance the
    /// location counter by the total size (values are emitted in pass 2).
    fn process_struct_instance_pass1(
        &mut self,
        label: Option<&str>,
        struct_name: &str,
        count: Option<&Expr>,
        init: Option<&Vec<(String, Expr)>>,
        line: &SourceLine,
    ) -> AsmResult<()> {
        let file = line.diag_file().to_string();
        let line_num = line.diag_line();
        let (count_val, total) = self.struct_instance_layout(struct_name, count, &file, line_num)?;
        if let Some(fields) = init {
            if fields.is_empty() {
                return Err(AsmError::new(
                    "Empty initializer list; write `name` for an uninitialized instance (contents undefined; zeroed by runtime startup)",
                )
                .ensure_location(&file, line_num));
            }
            self.validate_struct_init(struct_name, fields, &file, line_num)?;
        }
        if let Some(label) = label {
            self.define_struct_instance_symbols(label, struct_name, count_val, total, line)?;
        }
        // Both forms occupy the same space; uninitialized instances are a
        // pure reservation (`.storage`-like), initialized ones emit their
        // bytes in pass 2.
        self.out_reserve(total, None);
        Ok(())
    }

    /// Pass-2 handling of a struct instance/pool declaration: re-define the
    /// auto `label.end` symbol at the same address and emit the contents.
    fn process_struct_instance_pass2(
        &mut self,
        label: Option<&str>,
        struct_name: &str,
        count: Option<&Expr>,
        init: Option<&Vec<(String, Expr)>>,
        line: &SourceLine,
    ) -> AsmResult<()> {
        let file = line.diag_file().to_string();
        let line_num = line.diag_line();
        let (count_val, total) = self.struct_instance_layout(struct_name, count, &file, line_num)?;
        if let Some(label) = label {
            self.define_struct_instance_symbols(label, struct_name, count_val, total, line)?;
        }
        match init {
            None => self.out_reserve(total, None),
            Some(fields) => self.emit_struct_init(struct_name, fields, &file, line_num)?,
        }
        Ok(())
    }

    /// Emit an initialized struct instance in field order (flattened, parent
    /// fields first). Unnamed fields initialize to 0.
    fn emit_struct_init(
        &mut self,
        struct_name: &str,
        fields: &[(String, Expr)],
        file: &str,
        line_num: usize,
    ) -> AsmResult<()> {
        self.validate_struct_init(struct_name, fields, file, line_num)?;
        let plan: Vec<(StructFieldType, Option<Expr>)> = {
            let def = self
                .symbols
                .get_struct(struct_name)
                .expect("checked by validate_struct_init")
                .clone();
            def.fields
                .iter()
                .map(|f| {
                    let key = f.name.to_uppercase();
                    let expr = fields
                        .iter()
                        .find(|(n, _)| n.to_uppercase() == key)
                        .map(|(_, e)| e.clone());
                    (f.kind, expr)
                })
                .collect()
        };
        for (kind, expr) in &plan {
            match expr {
                Some(e) => match kind {
                    StructFieldType::Byte => self.emit_byte_expr(e)?,
                    StructFieldType::Word => self.emit_word_expr(e)?,
                    StructFieldType::Dword => self.emit_dword_expr(e)?,
                },
                None => {
                    for _ in 0..kind.size() {
                        self.out_emit_byte(0);
                    }
                }
            }
        }
        Ok(())
    }

    /// Rewrite `pool[k]` / `pool[k].field` token sequences into plain
    /// additions against the pool label: `pool + (k * size [+ field_offset])`.
    /// The index must evaluate to a known constant at the point of use and is
    /// range-checked against the pool's declared count. `[` has no other
    /// meaning in the assembler syntax, so rewriting at the token level is
    /// unambiguous; a pool *declaration* (`label: name[N]`) is skipped because
    /// its bracket directly follows the label's colon.
    fn expand_struct_indexing(&self, tokens: &[LocatedToken]) -> AsmResult<Vec<LocatedToken>> {
        if !tokens.iter().any(|t| matches!(t.value, Token::OpenBracket)) {
            return Ok(tokens.to_vec());
        }
        let mut out: Vec<LocatedToken> = Vec::new();
        let mut i = 0usize;
        while i < tokens.len() {
            let prev_is_colon = out
                .last()
                .map(|t| matches!(t.value, Token::Colon))
                .unwrap_or(false);
            if !prev_is_colon {
                if let (Token::Identifier(name), Some(Token::OpenBracket)) =
                    (&tokens[i].value, tokens.get(i + 1).map(|t| &t.value))
                {
                    // Find the matching closing bracket.
                    let mut depth = 1usize;
                    let mut j = i + 2;
                    while j < tokens.len() {
                        match tokens[j].value {
                            Token::OpenBracket => depth += 1,
                            Token::CloseBracket => {
                                depth -= 1;
                                if depth == 0 {
                                    break;
                                }
                            }
                            _ => {}
                        }
                        j += 1;
                    }
                    if j >= tokens.len() {
                        return Err(AsmError::new("Unmatched '[' in expression")
                            .with_location(tokens[i].loc.clone()));
                    }
                    // Expand nested indexing inside the brackets first.
                    let inner = self.expand_struct_indexing(&tokens[i + 2..j])?;
                    let (expr, consumed) = parse_expression(&inner)?;
                    if consumed != inner.len() {
                        return Err(AsmError::new(
                            "Unexpected token in struct pool index expression",
                        )
                        .with_location(inner[consumed].loc.clone()));
                    }
                    let index = self
                        .eval_expr(&expr)
                        .map_err(|e| e.ensure_location(&tokens[i].loc.file, tokens[i].loc.line))?;
                    // Optional `.field` after the closing bracket.
                    let mut after = j + 1;
                    let mut field: Option<String> = None;
                    if matches!(tokens.get(after).map(|t| &t.value), Some(Token::Dot)) {
                        match tokens.get(after + 1).map(|t| &t.value) {
                            Some(Token::Identifier(f)) => {
                                field = Some(f.clone());
                                after += 2;
                            }
                            _ => {
                                return Err(AsmError::new("Expected a field name after '.'")
                                    .with_location(tokens[after].loc.clone()));
                            }
                        }
                    }
                    self.finish_struct_index_rewrite(
                        tokens, i, after, name, field, index, &mut out,
                    )?;
                    i = after;
                    continue;
                }
            }
            out.push(tokens[i].clone());
            i += 1;
        }
        Ok(out)
    }

    /// Second half of `expand_struct_indexing`: resolve the pool metadata,
    /// range-check the index and emit the replacement tokens.
    fn finish_struct_index_rewrite(
        &self,
        tokens: &[LocatedToken],
        i: usize,
        after: usize,
        name: &str,
        field: Option<String>,
        index: i64,
        out: &mut Vec<LocatedToken>,
    ) -> AsmResult<()> {
        let meta = self.symbols.get_instance(name).ok_or_else(|| {
            AsmError::new(format!("'{}' is not a struct instance or pool", name))
                .with_location(tokens[i].loc.clone())
        })?;
        let count = meta.count.ok_or_else(|| {
            AsmError::new(format!(
                "'{}' is not a struct pool; index access requires the 'name[N]' form",
                name
            ))
            .with_location(tokens[i].loc.clone())
        })?;
        if index < 0 || index >= count {
            return Err(AsmError::new(format!(
                "Struct pool index {} is out of range for '{}[{}]'",
                index, name, count
            ))
            .with_location(tokens[i].loc.clone()));
        }
        let field_offset = match &field {
            Some(fname) => {
                let def = self
                    .symbols
                    .get_struct(&meta.struct_name)
                    .ok_or_else(|| {
                        AsmError::new(format!("Unknown struct '{}'", meta.struct_name))
                            .with_location(tokens[i].loc.clone())
                    })?;
                def.field(fname)
                    .map(|f| f.offset as i64)
                    .ok_or_else(|| {
                        AsmError::new(format!("Struct has no field '{}'", fname))
                            .with_location(tokens[after - 1].loc.clone())
                    })?
            }
            None => 0,
        };
        let size = self
            .symbols
            .get_struct(&meta.struct_name)
            .map(|d| d.size as i64)
            .unwrap_or(0);
        let delta = index * size + field_offset;
        let open_loc = tokens[i + 1].loc.clone();
        out.push(tokens[i].clone());
        out.push(LocatedToken::new(
            Token::Operator("+".to_string()),
            &open_loc.file,
            open_loc.line,
            open_loc.col,
        ));
        out.push(LocatedToken::new(
            Token::Number(delta),
            &open_loc.file,
            open_loc.line,
            open_loc.col,
        ));
        Ok(())
    }

    /// Switch to (or create) a section, syncing the location counter. Applies
    /// and clears any pending `.align` so the entered section receives the
    /// alignment requested just before the section/optional directive.
    fn switch_section(&mut self, name: &str) {
        if self.output_format != OutputFormat::Obj {
            return;
        }
        let idx = self.obj.section_index(name);
        self.obj.active = idx;
        if self.pending_align > 1 {
            self.obj.sections[idx].set_align(self.pending_align);
        }
        self.pending_align = 1;
        self.pc = self.obj.sections[idx].size as u16;
    }

    /// Advance the location counter (pass 1 size tracking), keeping the active
    /// section size in sync in object mode.
    fn advance_pc(&mut self, n: u16) {
        self.pending_align = 1;
        self.pc = self.pc.wrapping_add(n);
        if self.output_format == OutputFormat::Obj {
            self.obj.sections[self.obj.active].size += n as u32;
        }
    }

    /// Collect, pack, reserve and assign addresses for every `.pack` block in
    /// `lines`. Runs once per pass (guarded by `self.pack_laid_out`) the first
    /// time a `.pack` directive is reached, so trailing content receives the
    /// correct location counter in ROM mode. Object mode calls this once per
    /// block so size constants may depend on source definitions processed
    /// before that block. Pack blocks are runtime-only reservations: no bytes
    /// are emitted; labels are defined at their packed addresses.
    fn ensure_pack_laid_out(&mut self, lines: &[SourceLine]) -> AsmResult<()> {
        if self.output_format == OutputFormat::Rom {
            if self.pack_laid_out {
                return Ok(());
            }
            self.pack_laid_out = true;
        }

        let blocks = self.collect_pack_blocks(lines)?;
        if blocks.is_empty() {
            return Ok(());
        }

        let mut pack_scopes = HashMap::new();
        match self.output_format {
            OutputFormat::Rom => {
                let layout = compute_pack_layout(&blocks);
                self.define_pack_analysis_constants(&blocks, &layout)?;
                let base = round_up_u32(self.pc as u32, PACK_DOMAIN) as u16;
                for (bi, block) in blocks.iter().enumerate() {
                    let block_base = base as u32 + layout.offsets[bi];
                    for lbl in &block.labels {
                        let addr = (block_base + lbl.offset) as u16;
                        if lbl.is_local {
                            self.symbols.define_local_label(&lbl.name, addr, &block.file, block.line_num)?;
                        } else {
                            self.symbols.define_label(&lbl.name, addr, &block.file, block.line_num)?;
                            pack_scopes.insert(lbl.name.to_uppercase(), self.symbols.current_scope());
                        }
                    }
                }
                self.pack_arena_base = base;
                self.pack_arena_size = layout.arena_size;
                // Reserve the whole arena so inline content after the first
                // `.pack` resumes past it. No fill: the region is uninitialized.
                self.pc = base.wrapping_add(layout.arena_size as u16);
            }
            OutputFormat::Obj => {
                for block in &blocks {
                    let name = match block.kind {
                        PackKind::Filler => ".bss.pack",
                        PackKind::Align => ".bss.pack.align",
                        PackKind::Window => ".bss.pack.window",
                    };
                    let sec = self.obj.create_section(name);
                    for lbl in &block.labels {
                        let off = lbl.offset as u16;
                        if lbl.is_local {
                            self.symbols.define_local_label_in(&lbl.name, off, Some(sec), &block.file, block.line_num)?;
                        } else {
                            self.symbols.define_label_in(&lbl.name, off, Some(sec), &block.file, block.line_num)?;
                            pack_scopes.insert(lbl.name.to_uppercase(), self.symbols.current_scope());
                        }
                    }
                    self.obj.sections[sec].reserve(block.size);
                }
            }
        }

        // Constant definitions inside pack blocks are resolved after every pack
        // label is known, so cross-references within the arena work.
        for block in &blocks {
            for c in &block.consts {
                let local_scope = c.scope_label.as_ref()
                    .and_then(|name| pack_scopes.get(&name.to_uppercase()))
                    .copied();
                if self.output_format == OutputFormat::Obj && !c.is_local {
                    let rv = {
                        let symbols = &self.symbols;
                        eval_expr_reloc(&c.expr, &|sym, is_local_sym| {
                            let info = if is_local_sym {
                                local_scope
                                    .and_then(|scope| symbols.get_local_info_in_scope(sym, scope))
                                    .or_else(|| symbols.get_local_info(sym))
                            } else {
                                symbols.get_global_info(sym)
                            };
                            match info {
                                Some(info) => match (info.section, info.value) {
                                    (Some(section), value) => SymValue::Section {
                                        index: section,
                                        offset: value.unwrap_or(0),
                                    },
                                    (None, Some(value)) => SymValue::Absolute(value),
                                    (None, None) => SymValue::Undefined,
                                },
                                None => SymValue::Undefined,
                            }
                        }, 0, 0)
                    };
                    match rv {
                        Ok(rv) => match rv.target {
                            Some(crate::object::section::RelocTarget::Section(section)) => {
                                self.symbols.define_constant_in_section(
                                    &c.name,
                                    rv.addend,
                                    section,
                                    &c.file,
                                    c.line_num,
                                )?;
                            }
                            Some(crate::object::section::RelocTarget::Symbol(_))
                            | Some(crate::object::section::RelocTarget::ExtraSection(_)) => {
                                self.symbols.define_constant_deferred(
                                    &c.name,
                                    c.expr.clone(),
                                    &c.file,
                                    c.line_num,
                                )?;
                            }
                            None => {
                                self.symbols.define_constant(&c.name, rv.addend, &c.file, c.line_num)?;
                            }
                        },
                        Err(_) => {
                            self.symbols.define_constant_deferred(
                                &c.name,
                                c.expr.clone(),
                                &c.file,
                                c.line_num,
                            )?;
                        }
                    }
                    continue;
                }
                let resolver = |sym: &str| -> Option<i64> {
                    self.symbols.resolve(sym).or_else(|| {
                        local_scope
                            .and_then(|scope| self.symbols.resolve_local_in_scope(sym, scope))
                            .or_else(|| self.symbols.resolve_local(sym))
                    })
                };
                match eval_expr(&c.expr, &resolver, 0) {
                    Ok(val) => {
                        if c.is_local {
                            self.symbols.define_local_constant(&c.name, val, &c.file, c.line_num)?;
                        } else if self.symbols
                            .get_global_info(&c.name)
                            .and_then(|info| info.value)
                            .is_none()
                        {
                            self.symbols.define_constant(&c.name, val, &c.file, c.line_num)?;
                        }
                    }
                    Err(_) => {
                        if !c.is_local {
                            self.symbols.define_constant_deferred(&c.name, c.expr.clone(), &c.file, c.line_num)?;
                        }
                    }
                }
            }
        }

        Ok(())
    }

    /// Define ROM-mode pack metrics. Object-mode placement happens after
    /// linker GC, so the assembler cannot know its final arena or gaps.
    fn define_pack_analysis_constants(&mut self, blocks: &[PackBlockData], layout: &PackLayout) -> AsmResult<()> {
        let location = &blocks[0];
        let waste_bytes: u32 = layout.holes.iter().map(|(start, end)| end - start).sum();
        self.symbols.define_constant("__PACK_ARENA_SIZE", layout.arena_size as i64, &location.file, location.line_num)?;
        self.symbols.define_constant("__PACK_WASTE_BYTES", waste_bytes as i64, &location.file, location.line_num)?;
        self.symbols.define_constant("__PACK_WASTE_COUNT", layout.holes.len() as i64, &location.file, location.line_num)?;
        for (index, &(start, end)) in layout.holes.iter().enumerate() {
            self.symbols.define_constant(&format!("__PACK_WASTE_{}_OFFSET", index), start as i64, &location.file, location.line_num)?;
            self.symbols.define_constant(&format!("__PACK_WASTE_{}_SIZE", index), (end - start) as i64, &location.file, location.line_num)?;
        }
        Ok(())
    }

    /// Scan `lines` for every `.pack`/`.endpack` block, validating and
    /// measuring each. Returns the collected blocks in source order.
    fn collect_pack_blocks(&mut self, lines: &[SourceLine]) -> AsmResult<Vec<PackBlockData>> {
        let mut blocks = Vec::new();
        let mut i = 0;
        while i < lines.len() {
            let line = &lines[i];
            let tokens = match tokenize_line(&line.text, line.diag_file(), line.diag_line()) {
                Ok(t) => t,
                Err(_) => { i += 1; continue; }
            };
            if tokens.is_empty() { i += 1; continue; }
            let parsed = match parser::parse_line(&tokens, self.cpu_mode) {
                Ok(p) => p,
                Err(_) => { i += 1; continue; }
            };
            let kind = if parsed.len() == 1 {
                if let ParsedLine::Directive(Directive::Pack(k)) = &parsed[0] { Some(*k) } else { None }
            } else { None };

            if let Some(kind) = kind {
                let end = self.find_matching_block_end(lines, i, BlockKind::Pack)?;
                let block = self.collect_one_pack_block(lines, i, end, kind)?;
                blocks.push(block);
                i = end + 1;
            } else {
                i += 1;
            }
        }
        Ok(blocks)
    }

    /// Collect and validate the body of a single pack block spanning lines
    /// `start` (the `.pack`) .. `end` (the `.endpack`).
    fn collect_one_pack_block(&mut self, lines: &[SourceLine], start: usize, end: usize, kind: PackKind) -> AsmResult<PackBlockData> {
        let start_line = &lines[start];
        let mut size: u32 = 0;
        let mut labels: Vec<PackLabel> = Vec::new();
        let mut consts: Vec<PackConst> = Vec::new();
        let mut current_global_label: Option<String> = None;

        let mut idx = start + 1;
        while idx < end {
            let line = &lines[idx];
            idx += 1;
            // An instance can only attach to a label on this line.
            let mut last_label: Option<(String, bool)> = None;
            let tokens = tokenize_line(&line.text, line.diag_file(), line.diag_line())
                .map_err(|e| e.ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)))?;
            if tokens.is_empty() { continue; }
            let tokens = self
                .expand_struct_indexing(&tokens)
                .map_err(|e| e.ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)))?;
            let parsed = parser::parse_line(&tokens, self.cpu_mode)
                .map_err(|e| e.ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)))?;
            // A `.struct` definition emits no bytes, so it is allowed inside a
            // `.pack` block. Register it in pass 1 so instances that follow in
            // the same block can be measured; pass 2 re-scans pack blocks and
            // must not define the struct a second time.
            if parsed.len() == 1 {
                if let ParsedLine::Directive(Directive::StructDef { name, extends }) = &parsed[0] {
                    let struct_end = self.find_matching_block_end(lines, idx - 1, BlockKind::Struct)?;
                    if struct_end >= end {
                        return Err(AsmError::new("Missing .endstruct")
                            .ensure_location(line.diag_file(), line.diag_line())
                            .ensure_notes(expansion_notes(line)));
                    }
                    if !self.in_pass2 {
                        self.process_struct_body_pass1(
                            &lines[idx..struct_end],
                            name.clone(),
                            extends.clone(),
                            line,
                        )
                        .map_err(|e| e.ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)))?;
                    }
                    idx = struct_end + 1;
                    continue;
                }
            }
            for item in &parsed {
                match item {
                    ParsedLine::Empty => {}
                    ParsedLine::Label(name) => {
                        labels.push(PackLabel { name: name.clone(), is_local: false, offset: size });
                        current_global_label = Some(name.clone());
                        last_label = Some((name.clone(), false));
                    }
                    ParsedLine::LocalLabel(name) => {
                        labels.push(PackLabel { name: name.clone(), is_local: true, offset: size });
                        last_label = Some((name.clone(), true));
                    }
                    ParsedLine::ConstDef { name, is_local, expr } => {
                        consts.push(PackConst {
                            name: name.clone(),
                            is_local: *is_local,
                            expr: expr.clone(),
                            scope_label: current_global_label.clone(),
                            file: line.file.clone(),
                            line_num: line.line_num,
                        });
                        // A later `.storage` may use a preceding global
                        // constant (for example, `LEN = $200`). Define values
                        // that are resolvable before layout now; expressions
                        // involving packed labels are resolved after labels
                        // receive their final addresses below.
                        let is_resolved_global = self.symbols
                            .get_global_info(name)
                            .and_then(|info| info.value)
                            .is_some();
                        if !*is_local && !is_resolved_global {
                            if let Ok(value) = self.eval_expr(expr) {
                                self.symbols.define_constant(name, value, line.diag_file(), line.diag_line())?;
                            }
                        }
                    }
                    ParsedLine::Directive(Directive::Storage { length, filler }) => {
                        if filler.is_some() {
                            return Err(AsmError::new(".storage inside .pack must not specify a filler")
                                .ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)));
                        }
                        let len = self.eval_expr(length)
                            .map_err(|e| e.ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)))?;
                        if len < 0 {
                            return Err(AsmError::new(".storage length must be non-negative")
                                .ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)));
                        }
                        size += len as u32;
                    }
                    ParsedLine::StructInstance { struct_name, count, init } => {
                        if init.is_some() {
                            return Err(AsmError::new(
                                "Initialized struct instances are not allowed inside a .pack block",
                            )
                            .ensure_location(line.diag_file(), line.diag_line())
                            .ensure_notes(expansion_notes(line)));
                        }
                        let Some((label, is_local)) = last_label.clone() else {
                            return Err(AsmError::new(
                                "A struct instance declaration requires a label on the same line ('label: name')",
                            )
                            .ensure_location(line.diag_file(), line.diag_line())
                            .ensure_notes(expansion_notes(line)));
                        };
                        if is_local {
                            return Err(AsmError::new("Struct instances must use a global label")
                                .ensure_location(line.diag_file(), line.diag_line())
                                .ensure_notes(expansion_notes(line)));
                        }
                        let (count_val, total) = self
                            .struct_instance_layout(struct_name, count.as_ref(), line.diag_file(), line.diag_line())
                            .map_err(|e| e.ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)))?;
                        self.symbols.define_struct_instance(
                            &label,
                            struct_name,
                            count_val,
                            line.diag_file(),
                            line.diag_line(),
                        )?;
                        // `label.end` is resolved after the pack layout assigns
                        // final addresses to the block's labels.
                        consts.push(PackConst {
                            name: format!("{}.end", label),
                            is_local: false,
                            expr: Expr::BinaryOp {
                                op: crate::expr::BinaryOp::Add,
                                left: Box::new(Expr::Symbol(label.clone())),
                                right: Box::new(Expr::Number(total as i64)),
                            },
                            scope_label: current_global_label.clone(),
                            file: line.file.clone(),
                            line_num: line.line_num,
                        });
                        // `label.size` is layout-independent, but it is
                        // defined through the same post-layout pass as
                        // `label.end` for consistent ordering.
                        consts.push(PackConst {
                            name: format!("{}.size", label),
                            is_local: false,
                            expr: Expr::Number(total as i64),
                            scope_label: current_global_label.clone(),
                            file: line.file.clone(),
                            line_num: line.line_num,
                        });
                        size += total as u32;
                    }
                    ParsedLine::Directive(Directive::StructDef { .. })
                    | ParsedLine::Directive(Directive::EndStruct) => {
                        return Err(AsmError::new(
                            ".struct/.endstruct must be the only statement on their line",
                        )
                        .ensure_location(line.diag_file(), line.diag_line())
                        .ensure_notes(expansion_notes(line)));
                    }
                    _ => {
                        return Err(AsmError::new(
                            "Only labels, constant assignments, .storage, and .struct definitions are allowed inside a .pack block")
                            .ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)));
                    }
                }
            }
        }

        if labels.is_empty() {
            return Err(AsmError::new("A .pack block must define at least one label")
                .ensure_location(&start_line.file, start_line.line_num));
        }
        if size == 0 {
            return Err(AsmError::new("A .pack block must reserve at least one byte")
                .ensure_location(&start_line.file, start_line.line_num));
        }
        if kind == PackKind::Window && size > PACK_DOMAIN {
            return Err(AsmError::new(format!(
                ".pack window block is {} bytes but must not exceed {} bytes",
                size, PACK_DOMAIN))
                .ensure_location(&start_line.file, start_line.line_num));
        }

        Ok(PackBlockData {
            kind,
            size,
            labels,
            consts,
            file: start_line.file.clone(),
            line_num: start_line.line_num,
        })
    }

    /// Apply `.globl`/`.weak`/`.local` bindings, recording original-case names.
    fn apply_binding(&mut self, names: &[String], kind: BindingKind) {
        if self.output_format != OutputFormat::Obj {
            return;
        }
        let list = match kind {
            BindingKind::Global => &mut self.obj.globls,
            BindingKind::Weak => &mut self.obj.weaks,
            BindingKind::Local => &mut self.obj.locals,
        };
        for n in names {
            if !list.iter().any(|e| e.eq_ignore_ascii_case(n)) {
                list.push(n.clone());
            }
        }
    }

    fn resolve_deferred_constants(&mut self) -> AsmResult<()> {
        // Multiple passes until all constants are resolved
        for _ in 0..100 {
            let mut any_resolved = false;
            let unresolved: Vec<_> = self.symbols.all_globals()
                .iter()
                .filter(|(_, info)| info.value.is_none() && info.expr.is_some())
                .map(|(name, info)| (name.clone(), info.expr.clone().unwrap(), info.file.clone(), info.line))
                .collect();

            if unresolved.is_empty() {
                return Ok(());
            }

            for (name, expr, file, line) in unresolved {
                if self.output_format == OutputFormat::Obj {
                    // Object mode: evaluate relocatably so that aliases whose RHS
                    // is a (now-defined) section-relative label record their
                    // section affiliation, producing relocations when referenced.
                    let rv = {
                        let symbols = &self.symbols;
                        eval_expr_reloc(&expr, &|sym, is_local_sym| {
                            let info = if is_local_sym {
                                symbols.get_local_info(sym)
                            } else {
                                symbols.get_global_info(sym)
                            };
                            match info {
                                Some(i) => {
                                    if let Some(sec) = i.section {
                                        SymValue::Section { index: sec, offset: i.value.unwrap_or(0) }
                                    } else if let Some(v) = i.value {
                                        SymValue::Absolute(v)
                                    } else {
                                        SymValue::Undefined
                                    }
                                }
                                None => SymValue::Undefined,
                            }
                        }, 0, 0)
                    };
                    if let Ok(rv) = rv {
                        match &rv.target {
                            None => {
                                self.symbols.define_constant(&name, rv.addend, &file, line)?;
                                any_resolved = true;
                            }
                            Some(crate::object::section::RelocTarget::Section(sec)) => {
                                self.symbols.define_constant_in_section(&name, rv.addend, *sec, &file, line)?;
                                any_resolved = true;
                            }
                            Some(crate::object::section::RelocTarget::Symbol(_))
                            | Some(crate::object::section::RelocTarget::ExtraSection(_)) => {
                                // Still references an undefined symbol; retry.
                            }
                        }
                    }
                } else {
                    let resolver = |sym: &str| -> Option<i64> {
                        self.symbols.resolve(sym)
                    };
                    if let Ok(val) = eval_expr(&expr, &resolver, 0) {
                        self.symbols.define_constant(&name, val, &file, line)?;
                        any_resolved = true;
                    }
                }
            }

            if !any_resolved {
                // Check if there are still unresolved symbols
                let still_unresolved: Vec<_> = self.symbols.all_globals()
                    .iter()
                    .filter(|(_, info)| info.value.is_none())
                    .map(|(_, info)| {
                        if info.file.is_empty() {
                            info.original_name.clone()
                        } else {
                            format!("{} ({}:{})", info.original_name, info.file, info.line)
                        }
                    })
                    .collect();
                if !still_unresolved.is_empty() {
                    return Err(AsmError::new(format!(
                        "Unresolved symbols:\n{}",
                        still_unresolved.iter().map(|s| format!("  {}", s)).collect::<Vec<_>>().join("\n")
                    )));
                }
                break;
            }
        }
        Ok(())
    }

    fn text_byte_count(&self, items: &[TextItem]) -> usize {
        items.iter().map(|item| match item {
            TextItem::Str(s) => s.len(),
            TextItem::Char(_) => 1,
        }).sum()
    }

    fn encode_text_items(&self, items: &[TextItem]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for item in items {
            match item {
                TextItem::Str(s) => {
                    bytes.extend(self.encoding.encode_string(s));
                }
                TextItem::Char(c) => {
                    bytes.push(self.encoding.encode_char(*c));
                }
            }
        }
        bytes
    }

    /// Resolve a binary directive's operand relative to the file that contains
    /// the statement, so setup files can use paths relative to themselves.
    fn resolve_directive_file(&self, operand: &str, line: &SourceLine) -> AsmResult<PathBuf> {
        let source_dir = line
            .source_path
            .parent()
            .unwrap_or(self.resolver.compilation_dir());
        self.resolver
            .resolve(operand, source_dir)
            .map_err(|e| e.ensure_location(line.diag_file(), line.diag_line()).ensure_notes(expansion_notes(line)))
    }

    /// Build an error for a failed read/stat of a resolved directive file.
    fn directive_io_error(
        &self,
        action: &str,
        operand: &str,
        resolved: &Path,
        error: &std::io::Error,
        line: &SourceLine,
    ) -> AsmError {
        let mut message = format!("{} {}: {}", action, operand, error);
        let resolved_display = source_display(resolved, self.resolver.compilation_dir());
        if resolved_display != operand {
            message.push_str(&format!(" (resolved to {})", resolved_display));
        }
        AsmError::new(message)
            .ensure_location(line.diag_file(), line.diag_line())
            .ensure_notes(expansion_notes(line))
    }
}

#[derive(Clone, Copy)]
enum BlockKind {
    If,
    Loop,
    Optional,
    Pack,
    Struct,
}

#[derive(Clone, Copy)]
enum BindingKind {
    Global,
    Weak,
    Local,
}

impl BlockKind {
    fn end_directive_name(self) -> &'static str {
        match self {
            BlockKind::If => ".endif",
            BlockKind::Loop => ".endloop",
            BlockKind::Optional => ".endoptional",
            BlockKind::Pack => ".endpack",
            BlockKind::Struct => ".endstruct",
        }
    }
}

enum ControlDirective<'a> {
    If(&'a Expr),
    EndIf,
    Loop(&'a Expr),
    EndLoop,
    Optional,
    EndOptional,
    Pack,
    EndPack,
    Struct { name: &'a str, extends: Option<&'a String> },
    EndStruct,
}

/// Build human-readable notes describing the macro invocation chain that led
/// to `line`. Ordered innermost caller first, so the first note is the macro
/// invocation closest to the failing line and the last note is the outermost.
/// Returns an empty vector for ordinary (non-expanded) lines.
fn expansion_notes(line: &SourceLine) -> Vec<String> {
    let mut notes = Vec::new();
    for site in line.expansion.iter().rev() {
        if site.kind == ExpansionKind::Macro {
            let name = site.name.clone().unwrap_or_default();
            notes.push(format!(
                "in expansion of macro '{}', invoked at {}:{}",
                name, site.invocation_file, site.invocation_line
            ));
        }
    }
    notes
}

fn instruction_column(tokens: &[LocatedToken], mnemonic: &str) -> u32 {
    tokens.iter()
        .find_map(|token| match &token.value {
            Token::Identifier(value) if value.eq_ignore_ascii_case(mnemonic) => Some(token.loc.col as u32),
            _ => None,
        })
        .unwrap_or(0)
}

fn directive_emission_kind(dir: &Directive) -> Option<EmissionKind> {
    match dir {
        Directive::Byte(_) | Directive::Word(_) | Directive::Dword(_) | Directive::Text(_) | Directive::IncBin { .. } => Some(EmissionKind::Data),
        Directive::Storage { .. } => Some(EmissionKind::Storage),
        Directive::Align(_) => Some(EmissionKind::Padding),
        _ => None,
    }
}

/// The 0x100-byte alignment/window domain used by `.pack` blocks.
const PACK_DOMAIN: u32 = 0x100;

/// A label defined inside a pack block, with its offset from the block start.
struct PackLabel {
    name: String,
    is_local: bool,
    offset: u32,
}

/// A constant assignment appearing inside a pack block.
struct PackConst {
    name: String,
    is_local: bool,
    expr: Expr,
    /// Global pack label whose local scope was active at this definition.
    scope_label: Option<String>,
    file: String,
    line_num: usize,
}

/// A collected, measured pack block.
struct PackBlockData {
    kind: PackKind,
    size: u32,
    labels: Vec<PackLabel>,
    consts: Vec<PackConst>,
    file: String,
    line_num: usize,
}

/// Final layout of a collected pack arena. Holes are half-open arena-relative
/// ranges that remain unoccupied after the packer has placed every block.
struct PackLayout {
    offsets: Vec<u32>,
    arena_size: u32,
    holes: Vec<(u32, u32)>,
}

fn round_up_u32(x: u32, m: u32) -> u32 {
    ((x + m - 1) / m) * m
}

/// True when a block of `size` bytes placed at `pos` would cross a
/// `PACK_DOMAIN` boundary.
fn pack_straddles(pos: u32, size: u32) -> bool {
    size != 0 && (pos / PACK_DOMAIN) != ((pos + size - 1) / PACK_DOMAIN)
}

/// Try to place a block of `size` bytes in the hole `[hs, he)`. For windows the
/// placement must not straddle a `PACK_DOMAIN` boundary. Returns the chosen
/// position on success.
fn fit_in_hole(hs: u32, he: u32, size: u32, is_window: bool) -> Option<u32> {
    if he - hs < size {
        return None;
    }
    if !is_window || !pack_straddles(hs, size) {
        return Some(hs);
    }
    let p = round_up_u32(hs, PACK_DOMAIN);
    if p + size <= he { Some(p) } else { None }
}

/// Compute packed offsets for every block. Mirrors `temp/pack/pack.py`:
/// align anchors are laid out first in descending-size order (rounding the
/// cursor to `PACK_DOMAIN`, turning skipped ranges into holes); windows are
/// then placed (descending size, best-fit, non-straddling) followed by fillers.
/// When an appended window bumps past a boundary the skipped bytes are
/// registered as a hole so later blocks can reuse them. Returns per-block
/// offsets (in source order), arena size, and all unused interior holes.
fn compute_pack_layout(blocks: &[PackBlockData]) -> PackLayout {
    let n = blocks.len();
    let mut offsets = vec![0u32; n];
    let mut holes: Vec<(u32, u32)> = Vec::new();

    let size_desc = |a: &usize, b: &usize| {
        blocks[*b].size.cmp(&blocks[*a].size).then(a.cmp(b))
    };

    // 1) Anchors (align) skeleton, descending size.
    let mut anchors: Vec<usize> = (0..n).filter(|&i| blocks[i].kind == PackKind::Align).collect();
    anchors.sort_by(size_desc);
    let mut cursor = 0u32;
    for &i in &anchors {
        let start = round_up_u32(cursor, PACK_DOMAIN);
        if start > cursor {
            holes.push((cursor, start));
        }
        offsets[i] = start;
        cursor = start + blocks[i].size;
    }
    let mut append_cursor = cursor;

    // 2) Fill order: windows (desc) then fillers (desc).
    let mut windows: Vec<usize> = (0..n).filter(|&i| blocks[i].kind == PackKind::Window).collect();
    windows.sort_by(size_desc);
    let mut fillers: Vec<usize> = (0..n).filter(|&i| blocks[i].kind == PackKind::Filler).collect();
    fillers.sort_by(size_desc);
    let fill: Vec<usize> = windows.into_iter().chain(fillers).collect();

    for &i in &fill {
        let size = blocks[i].size;
        let is_window = blocks[i].kind == PackKind::Window;

        // Best-fit: smallest hole that can accommodate the block.
        let mut best: Option<(usize, u32, u32)> = None; // (hole idx, pos, room)
        for (hi, &(hs, he)) in holes.iter().enumerate() {
            if let Some(pos) = fit_in_hole(hs, he, size, is_window) {
                let room = he - hs;
                if best.map_or(true, |(_, _, br)| room < br) {
                    best = Some((hi, pos, room));
                }
            }
        }

        if let Some((hi, pos, _)) = best {
            let (hs, he) = holes.remove(hi);
            if pos > hs {
                holes.push((hs, pos));
            }
            if pos + size < he {
                holes.push((pos + size, he));
            }
            holes.sort();
            offsets[i] = pos;
        } else {
            let mut pos = append_cursor;
            if is_window && pack_straddles(pos, size) {
                let newpos = round_up_u32(pos, PACK_DOMAIN);
                if newpos > append_cursor {
                    holes.push((append_cursor, newpos));
                    holes.sort();
                }
                pos = newpos;
            }
            offsets[i] = pos;
            append_cursor = pos + size;
        }
    }

    holes.sort();
    PackLayout {
        offsets,
        arena_size: append_cursor.max(cursor),
        holes,
    }
}

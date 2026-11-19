//! The libghostty-vt 1.0.1 WebAssembly module, driven under `wasmtime`, as an
//! [`Engine`] (ADR 0101).
//!
//! The module has no imports. Everything goes through its exported C API, with
//! pointers as 32-bit offsets into its linear memory. Struct layouts below
//! come from the public 1.0.1 headers (`include/ghostty/vt/*.h`) for wasm32,
//! and [`GhosttyOracle::layout_self_check`] confirms them at run time against
//! the module's own `ghostty_type_json()` report.
//!
//! Clean-room rule: this adapter uses only the published C API and its
//! documentation. When the oracle and our engine disagree, decide from the
//! specifications (ECMA-48, DEC STD 070, xterm ctlseqs), never from Ghostty's
//! source.

use std::cell::RefCell;
use std::sync::OnceLock;

use crabitty_vt_core::{
    Attributes, CellState, CellWidth, Color, CursorState, Engine, Mode, Screen, Size, Style,
    Underline,
};
use wasmtime::{Caller, Func, Instance, Memory, Module, Ref, Store, TypedFunc};

use crate::BoxError;
use crate::store::{self, Located, OracleEntry};

// --- C API constants (public 1.0.1 headers) --------------------------------

const GHOSTTY_SUCCESS: i32 = 0;

// GhosttyTerminalOption (terminal.h)
const OPT_WRITE_PTY: i32 = 2;
const OPT_SIZE: i32 = 7;

// GhosttyTerminalData (terminal.h)
const DATA_COLS: i32 = 1;
const DATA_ROWS: i32 = 2;
const DATA_TITLE: i32 = 12;
const DATA_SCROLLBACK_ROWS: i32 = 15;
const DATA_CURSOR_X: i32 = 3;
const DATA_CURSOR_Y: i32 = 4;
const DATA_CURSOR_PENDING_WRAP: i32 = 5;
const DATA_ACTIVE_SCREEN: i32 = 6;
const DATA_CURSOR_VISIBLE: i32 = 7;
const DATA_MODE: i32 = 37;
const DATA_VT_GROUND: i32 = 38;

// GhosttyPointTag (point.h)
const POINT_TAG_ACTIVE: i32 = 0;

// GhosttyCellData (screen.h)
const CELL_DATA_CONTENT_TAG: i32 = 2;
const CELL_DATA_WIDE: i32 = 3;
const CELL_DATA_COLOR_PALETTE: i32 = 10;
const CELL_DATA_COLOR_RGB: i32 = 11;

// GhosttyCellContentTag (screen.h)
const CONTENT_BG_COLOR_PALETTE: i32 = 2;
const CONTENT_BG_COLOR_RGB: i32 = 3;

// GhosttyCellWide (screen.h)
const WIDE_WIDE: i32 = 1;
const WIDE_SPACER_TAIL: i32 = 2;

// GhosttyRowData (screen.h)
const ROW_DATA_WRAP: i32 = 1;

// GhosttyStyleColorTag (style.h)
const STYLE_COLOR_PALETTE: u8 = 1;
const STYLE_COLOR_RGB: u8 = 2;

// GhosttyStyleFlags bits (style.h)
const FLAG_BOLD: u16 = 1 << 0;
const FLAG_ITALIC: u16 = 1 << 1;
const FLAG_FAINT: u16 = 1 << 2;
const FLAG_BLINK: u16 = 1 << 3;
const FLAG_INVERSE: u16 = 1 << 4;
const FLAG_INVISIBLE: u16 = 1 << 5;
const FLAG_STRIKETHROUGH: u16 = 1 << 6;
const FLAG_OVERLINE: u16 = 1 << 7;
const UNDERLINE_SHIFT: u16 = 8;
const UNDERLINE_MASK: u16 = 0x7 << UNDERLINE_SHIFT;

// --- wasm32 layouts (checked by layout_self_check) --------------------------

/// `GhosttyPoint`: `int tag` at 0, union (8-aligned, 16 bytes) at 8;
/// coordinate `uint16_t x` at 8, `uint32_t y` at 12. Size 24.
const POINT_SIZE: u32 = 24;
/// `GhosttyGridRef` on wasm32: `void* node`, `uint16_t x`, `uint16_t y`. Size 8.
const GRID_REF_SIZE: u32 = 8;
/// `GhosttyStyle`: three 4-byte `GhosttyStyleColor` (u8 tag + 3-byte union),
/// then `uint16_t flags`, `uint16_t reserved`. Size 16.
const STYLE_SIZE: u32 = 16;
/// `GhosttyTerminalModeConfig`: `uint16_t mode`, `bool value`. Size 4.
const MODE_CONFIG_SIZE: u32 = 4;

// Scratch area offsets (one allocation, reused by every call).
const S_OUT: u32 = 0; // 16 bytes for scalar outputs
const S_POINT: u32 = 16; // GhosttyPoint
const S_REF: u32 = 40; // GhosttyGridRef
const S_CELL: u32 = 48; // GhosttyCell / GhosttyRow (u64)
const S_STYLE: u32 = 56; // GhosttyStyle
const S_COUNT: u32 = 72; // size_t out_written
const S_MODE: u32 = 80; // GhosttyTerminalModeConfig
const S_GRAPHEME: u32 = 96; // up to GRAPHEME_CAP u32 codepoints
const GRAPHEME_CAP: u32 = 32;
const SCRATCH_LEN: u32 = S_GRAPHEME + GRAPHEME_CAP * 4;

const FEED_CHUNK: usize = 64 * 1024;

/// Nominal cell size in pixels reported to XTWINOPS 14/16 queries. The
/// oracle has no window; any fixed value keeps pixel reports deterministic.
const CELL_PX: (u32, u32) = (10, 20);

/// Per-store host state: replies the module asked us to write to the "pty",
/// and the geometry the size callback reports.
#[derive(Default)]
struct HostState {
    replies: Vec<u8>,
    size: Size,
}

struct Api {
    alloc: TypedFunc<i32, i32>,
    free: TypedFunc<(i32, i32), ()>,
    alloc_opaque: TypedFunc<(), i32>,
    take_opaque: TypedFunc<i32, i32>,
    free_opaque: TypedFunc<i32, ()>,
    terminal_new: TypedFunc<(i32, i32, i32, i32), i32>,
    terminal_free: TypedFunc<i32, ()>,
    terminal_reset: TypedFunc<i32, ()>,
    terminal_resize: TypedFunc<(i32, i32, i32, i32, i32), i32>,
    terminal_set: TypedFunc<(i32, i32, i32), i32>,
    vt_write: TypedFunc<(i32, i32, i32), ()>,
    terminal_get: TypedFunc<(i32, i32, i32), i32>,
    grid_ref: TypedFunc<(i32, i32, i32), i32>,
    grid_ref_cell: TypedFunc<(i32, i32), i32>,
    grid_ref_row: TypedFunc<(i32, i32), i32>,
    grid_ref_graphemes: TypedFunc<(i32, i32, i32, i32), i32>,
    grid_ref_style: TypedFunc<(i32, i32), i32>,
    cell_get: TypedFunc<(i64, i32, i32), i32>,
    row_get: TypedFunc<(i64, i32, i32), i32>,
    type_json: TypedFunc<(), i32>,
}

impl Api {
    fn new(store: &mut Store<HostState>, instance: &Instance) -> wasmtime::Result<Self> {
        macro_rules! f {
            ($name:literal) => {
                instance.get_typed_func(&mut *store, $name)?
            };
        }
        Ok(Self {
            alloc: f!("ghostty_wasm_alloc"),
            free: f!("ghostty_wasm_free"),
            alloc_opaque: f!("ghostty_wasm_alloc_opaque"),
            take_opaque: f!("ghostty_wasm_take_opaque"),
            free_opaque: f!("ghostty_wasm_free_opaque"),
            terminal_new: f!("ghostty_terminal_new"),
            terminal_free: f!("ghostty_terminal_free"),
            terminal_reset: f!("ghostty_terminal_reset"),
            terminal_resize: f!("ghostty_terminal_resize"),
            terminal_set: f!("ghostty_terminal_set"),
            vt_write: f!("ghostty_terminal_vt_write"),
            terminal_get: f!("ghostty_terminal_get"),
            grid_ref: f!("ghostty_terminal_grid_ref"),
            grid_ref_cell: f!("ghostty_grid_ref_cell"),
            grid_ref_row: f!("ghostty_grid_ref_row"),
            grid_ref_graphemes: f!("ghostty_grid_ref_graphemes"),
            grid_ref_style: f!("ghostty_grid_ref_style"),
            cell_get: f!("ghostty_cell_get"),
            row_get: f!("ghostty_row_get"),
            type_json: f!("ghostty_type_json"),
        })
    }
}

struct Inner {
    store: Store<HostState>,
    memory: Memory,
    api: Api,
    terminal: i32,
    scratch: i32,
}

/// Compiled module, shared by every oracle instance in the process (compiling
/// the 1.2 MB module is the expensive step; instantiating is cheap).
struct Compiled {
    engine: wasmtime::Engine,
    module: Module,
    entry: OracleEntry,
}

static COMPILED: OnceLock<Result<Option<Compiled>, String>> = OnceLock::new();

fn compiled() -> Result<Option<&'static Compiled>, BoxError> {
    let slot = COMPILED.get_or_init(|| {
        let load = || -> Result<Option<Compiled>, BoxError> {
            let entry = store::ghostty_vt()?;
            let bytes = match store::locate(&entry)? {
                Located::Ready { bytes, .. } => bytes,
                Located::Absent(_) => return Ok(None),
            };
            let engine = wasmtime::Engine::default();
            let module = Module::new(&engine, &bytes)
                .map_err(|e| format!("compiling the oracle module: {e}"))?;
            Ok(Some(Compiled {
                engine,
                module,
                entry,
            }))
        };
        load().map_err(|e| e.to_string())
    });
    match slot {
        Ok(c) => Ok(c.as_ref()),
        Err(e) => Err(e.clone().into()),
    }
}

/// Whether the oracle can be used here.
///
/// `Ok(None)`: ready. `Ok(Some(reason))`: not installed, so tests skip with
/// `reason`. `Err(_)`: installed but unusable (failed verification or failed
/// to compile); callers must fail, never skip.
pub fn availability() -> Result<Option<String>, String> {
    match compiled() {
        Ok(Some(_)) => Ok(None),
        Ok(None) => {
            let entry = store::ghostty_vt().map_err(|e| e.to_string())?;
            match store::locate(&entry) {
                Ok(Located::Absent(msg)) => Ok(Some(msg)),
                Ok(Located::Ready { .. }) => {
                    Err("oracle appeared after the first lookup in this process; rerun".into())
                }
                Err(e) => Err(e.to_string()),
            }
        }
        Err(e) => Err(e.to_string()),
    }
}

/// For tests: `true` if the oracle is ready, `false` (after printing a SKIP
/// line) if it is not installed. Panics if it is installed but broken.
pub fn ready_or_skip() -> bool {
    match availability() {
        Ok(None) => true,
        Ok(Some(reason)) => {
            eprintln!("SKIP: {reason}");
            false
        }
        Err(e) => panic!("oracle present but unusable: {e}"),
    }
}

/// libghostty-vt running in a `wasmtime` sandbox, behind the [`Engine`] trait.
pub struct GhosttyOracle {
    name: String,
    size: Size,
    inner: RefCell<Inner>,
}

impl std::fmt::Debug for GhosttyOracle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GhosttyOracle")
            .field("name", &self.name)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

fn check(what: &str, rc: i32) -> wasmtime::Result<()> {
    if rc == GHOSTTY_SUCCESS {
        Ok(())
    } else {
        Err(wasmtime::format_err!("{what} returned GhosttyResult {rc}"))
    }
}

fn host_reply(
    mut caller: Caller<'_, HostState>,
    _terminal: i32,
    _userdata: i32,
    ptr: i32,
    len: i32,
) {
    let Some(memory) = caller
        .get_export("memory")
        .and_then(wasmtime::Extern::into_memory)
    else {
        return;
    };
    let (Ok(start), Ok(len)) = (usize::try_from(ptr), usize::try_from(len)) else {
        return;
    };
    let mut buf = vec![0u8; len];
    if memory.read(&caller, start, &mut buf).is_ok() {
        caller.data_mut().replies.extend_from_slice(&buf);
    }
}

/// `GhosttyTerminalSizeFn`: fills a `GhosttySizeReportSize` (rows u16 at 0,
/// columns u16 at 2, cell_width u32 at 4, cell_height u32 at 8; checked by
/// `layout_self_check`) so XTWINOPS size queries (CSI 14/16/18/19 t) are
/// answered, as a real terminal window would. esctest2 reads the screen
/// size this way before every test.
fn host_size(mut caller: Caller<'_, HostState>, _terminal: i32, _userdata: i32, out: i32) -> i32 {
    let Some(memory) = caller
        .get_export("memory")
        .and_then(wasmtime::Extern::into_memory)
    else {
        return 0;
    };
    let size = caller.data().size;
    let mut buf = [0u8; 12];
    buf[0..2].copy_from_slice(&size.rows.to_le_bytes());
    buf[2..4].copy_from_slice(&size.cols.to_le_bytes());
    buf[4..8].copy_from_slice(&CELL_PX.0.to_le_bytes());
    buf[8..12].copy_from_slice(&CELL_PX.1.to_le_bytes());
    let Ok(start) = usize::try_from(out) else {
        return 0;
    };
    i32::from(memory.write(&mut caller, start, &buf).is_ok())
}

impl GhosttyOracle {
    /// Creates an oracle terminal of `size`. Returns `Ok(None)` when the oracle
    /// module is not in the cache (callers skip), and an error when it is
    /// present but fails verification or cannot be instantiated.
    pub fn new(size: Size) -> Result<Option<Self>, BoxError> {
        let Some(c) = compiled()? else {
            return Ok(None);
        };
        let mut store = Store::new(
            &c.engine,
            HostState {
                replies: Vec::new(),
                size: Size::new(size.cols.max(1), size.rows.max(1)),
            },
        );
        let instance = Instance::new(&mut store, &c.module, &[])?;
        let memory = instance
            .get_memory(&mut store, "memory")
            .ok_or("oracle module exports no memory")?;
        let api = Api::new(&mut store, &instance)?;
        let size = Size::new(size.cols.max(1), size.rows.max(1));

        let slot = api.alloc_opaque.call(&mut store, ())?;
        if slot == 0 {
            return Err("ghostty_wasm_alloc_opaque failed".into());
        }
        let rc = api.terminal_new.call(
            &mut store,
            (0, slot, i32::from(size.cols), i32::from(size.rows)),
        )?;
        check("ghostty_terminal_new", rc)?;
        let terminal = api.take_opaque.call(&mut store, slot)?;
        api.free_opaque.call(&mut store, slot)?;

        // Register the WRITE_PTY callback: put a host function into the
        // module's growable function table and pass its index as the function
        // pointer. Signature: void(GhosttyTerminal, void*, const uint8_t*, size_t).
        let table = instance
            .get_table(&mut store, "__indirect_function_table")
            .ok_or("oracle module exports no function table")?;
        let reply_fn = Func::wrap(&mut store, host_reply);
        let index = table.grow(&mut store, 1, Ref::Func(Some(reply_fn)))?;
        let index = i32::try_from(index).map_err(|_| "function table index overflow")?;
        check(
            "ghostty_terminal_set(WRITE_PTY)",
            api.terminal_set
                .call(&mut store, (terminal, OPT_WRITE_PTY, index))?,
        )?;

        let size_fn = Func::wrap(&mut store, host_size);
        let index = table.grow(&mut store, 1, Ref::Func(Some(size_fn)))?;
        let index = i32::try_from(index).map_err(|_| "function table index overflow")?;
        check(
            "ghostty_terminal_set(SIZE)",
            api.terminal_set
                .call(&mut store, (terminal, OPT_SIZE, index))?,
        )?;

        let scratch = api.alloc.call(&mut store, SCRATCH_LEN as i32)?;
        if scratch == 0 {
            return Err("ghostty_wasm_alloc(scratch) failed".into());
        }
        Ok(Some(Self {
            name: format!("{} {} (wasm)", c.entry.name, c.entry.version),
            size,
            inner: RefCell::new(Inner {
                store,
                memory,
                api,
                terminal,
                scratch,
            }),
        }))
    }

    /// The module's own description of its ABI (`ghostty_type_json()`).
    pub fn type_json(&self) -> Result<String, BoxError> {
        let mut inner = self.inner.borrow_mut();
        let Inner {
            store, memory, api, ..
        } = &mut *inner;
        let ptr = api.type_json.call(&mut *store, ())?;
        let data = memory.data(&*store);
        let start = usize::try_from(ptr)?;
        let end = data[start..]
            .iter()
            .position(|&b| b == 0)
            .ok_or("type json not NUL-terminated")?;
        Ok(String::from_utf8_lossy(&data[start..start + end]).into_owned())
    }

    /// Confirms the hand-written struct layouts against `ghostty_type_json()`.
    /// Returns a description of each mismatch; empty means all layouts agree.
    pub fn layout_self_check(&self) -> Result<Vec<String>, BoxError> {
        let json = self.type_json()?;
        let mut problems = Vec::new();
        let expect: &[LayoutExpectation] = &[
            ("GhosttyPoint", &[("tag", 0), ("value", 8)], POINT_SIZE),
            ("GhosttyPointCoordinate", &[("x", 0), ("y", 4)], 8),
            ("GhosttyStyleColor", &[("tag", 0), ("value", 1)], 4),
            (
                "GhosttyGridRef",
                &[("node", 0), ("x", 4), ("y", 6)],
                GRID_REF_SIZE,
            ),
            (
                "GhosttyStyle",
                &[
                    ("fg_color", 0),
                    ("bg_color", 4),
                    ("underline_color", 8),
                    ("flags", 12),
                ],
                STYLE_SIZE,
            ),
            (
                "GhosttyTerminalModeConfig",
                &[("mode", 0), ("value", 2)],
                MODE_CONFIG_SIZE,
            ),
            (
                "GhosttySizeReportSize",
                &[
                    ("rows", 0),
                    ("columns", 2),
                    ("cell_width", 4),
                    ("cell_height", 8),
                ],
                12,
            ),
            ("GhosttyString", &[("ptr", 0), ("len", 4)], 8),
        ];
        for (ty, fields, size) in expect {
            match json_struct(&json, ty) {
                None => problems.push(format!("{ty}: not described by ghostty_type_json()")),
                Some(obj) => {
                    if json_number(obj, "size") != Some(*size) {
                        problems.push(format!(
                            "{ty}: size {:?}, adapter assumes {size}",
                            json_number(obj, "size")
                        ));
                    }
                    for (field, off) in *fields {
                        let got = json_field_offset(obj, field);
                        if got != Some(*off) {
                            problems.push(format!(
                                "{ty}.{field}: offset {got:?}, adapter assumes {off}"
                            ));
                        }
                    }
                }
            }
        }
        Ok(problems)
    }
}

/// Struct name, `(field, offset)` pairs, and total size.
type LayoutExpectation = (&'static str, &'static [(&'static str, u32)], u32);

// Minimal, purpose-built readers for the flat JSON that ghostty_type_json()
// returns. They look for `"Name":{ ... }` and `"field":{..."offset":N...}`.
// Good enough for a self-check; a mismatch shows up as a reported problem.
fn json_struct<'a>(json: &'a str, name: &str) -> Option<&'a str> {
    let key = format!("\"{name}\":");
    let start = json.find(&key)? + key.len();
    let rest = &json[start..];
    let open = rest.find('{')?;
    let mut depth = 0usize;
    for (i, ch) in rest[open..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&rest[open..open + i + 1]);
                }
            }
            _ => {}
        }
    }
    None
}

fn json_number(obj: &str, key: &str) -> Option<u32> {
    // Top-level key only: skip nested objects.
    let mut depth = 0usize;
    let pat = format!("\"{key}\":");
    let bytes = obj.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'{' => depth += 1,
            b'}' => depth = depth.saturating_sub(1),
            b'"' if depth == 1 && obj[i..].starts_with(&pat) => {
                let num: String = obj[i + pat.len()..]
                    .chars()
                    .skip_while(|c| c.is_whitespace())
                    .take_while(char::is_ascii_digit)
                    .collect();
                return num.parse().ok();
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn json_field_offset(obj: &str, field: &str) -> Option<u32> {
    let inner = json_struct(obj, field)?;
    json_number(inner, "offset")
}

/// Address of a scratch slot.
fn sp(scratch: i32, off: u32) -> i32 {
    scratch + off as i32
}

impl Inner {
    fn rd(&self, off: u32, buf: &mut [u8]) {
        let addr = self.scratch as u32 as usize + off as usize;
        self.memory
            .read(&self.store, addr, buf)
            .expect("oracle scratch read out of bounds");
    }

    fn wr(&mut self, off: u32, buf: &[u8]) {
        let addr = self.scratch as u32 as usize + off as usize;
        self.memory
            .write(&mut self.store, addr, buf)
            .expect("oracle scratch write out of bounds");
    }

    fn rd_u8(&self, off: u32) -> u8 {
        let mut b = [0u8; 1];
        self.rd(off, &mut b);
        b[0]
    }

    fn rd_u16(&self, off: u32) -> u16 {
        let mut b = [0u8; 2];
        self.rd(off, &mut b);
        u16::from_le_bytes(b)
    }

    fn rd_u32(&self, off: u32) -> u32 {
        let mut b = [0u8; 4];
        self.rd(off, &mut b);
        u32::from_le_bytes(b)
    }

    fn rd_u64(&self, off: u32) -> u64 {
        let mut b = [0u8; 8];
        self.rd(off, &mut b);
        u64::from_le_bytes(b)
    }

    /// `ghostty_terminal_get` into the scratch output slot.
    fn get(&mut self, data: i32) -> wasmtime::Result<()> {
        self.wr(S_OUT, &[0u8; 16]);
        let rc = self.api.terminal_get.call(
            &mut self.store,
            (self.terminal, data, sp(self.scratch, S_OUT)),
        )?;
        check("ghostty_terminal_get", rc)
    }

    fn get_u16(&mut self, data: i32) -> wasmtime::Result<u16> {
        self.get(data)?;
        Ok(self.rd_u16(S_OUT))
    }

    fn get_bool(&mut self, data: i32) -> wasmtime::Result<bool> {
        self.get(data)?;
        Ok(self.rd_u8(S_OUT) != 0)
    }

    fn get_i32(&mut self, data: i32) -> wasmtime::Result<i32> {
        self.get(data)?;
        Ok(self.rd_u32(S_OUT) as i32)
    }

    /// Resolves an active-area point into the scratch grid ref.
    fn grid_ref(&mut self, row: u16, col: u16) -> wasmtime::Result<bool> {
        let mut point = [0u8; POINT_SIZE as usize];
        point[0..4].copy_from_slice(&POINT_TAG_ACTIVE.to_le_bytes());
        point[8..10].copy_from_slice(&col.to_le_bytes());
        point[12..16].copy_from_slice(&u32::from(row).to_le_bytes());
        self.wr(S_POINT, &point);
        self.wr(S_REF, &[0u8; GRID_REF_SIZE as usize]);
        let rc = self.api.grid_ref.call(
            &mut self.store,
            (
                self.terminal,
                sp(self.scratch, S_POINT),
                sp(self.scratch, S_REF),
            ),
        )?;
        Ok(rc == GHOSTTY_SUCCESS)
    }

    fn cell_data(&mut self, cell: u64, data: i32) -> wasmtime::Result<u32> {
        self.wr(S_OUT, &[0u8; 16]);
        let rc = self.api.cell_get.call(
            &mut self.store,
            (cell as i64, data, sp(self.scratch, S_OUT)),
        )?;
        check("ghostty_cell_get", rc)?;
        Ok(self.rd_u32(S_OUT))
    }

    fn style_color(&self, off: u32) -> Color {
        let tag = self.rd_u8(off);
        match tag {
            STYLE_COLOR_PALETTE => Color::Palette(self.rd_u8(off + 1)),
            STYLE_COLOR_RGB => Color::Rgb(
                self.rd_u8(off + 1),
                self.rd_u8(off + 2),
                self.rd_u8(off + 3),
            ),
            _ => Color::Default,
        }
    }

    fn cell(&mut self, row: u16, col: u16) -> wasmtime::Result<Option<CellState>> {
        if !self.grid_ref(row, col)? {
            return Ok(None);
        }
        let r = sp(self.scratch, S_REF);

        // Cell value (a u64) for width and background-only content.
        let rc = self
            .api
            .grid_ref_cell
            .call(&mut self.store, (r, sp(self.scratch, S_CELL)))?;
        check("ghostty_grid_ref_cell", rc)?;
        let cell = self.rd_u64(S_CELL);
        let wide = self.cell_data(cell, CELL_DATA_WIDE)? as i32;
        let content = self.cell_data(cell, CELL_DATA_CONTENT_TAG)? as i32;

        // Grapheme cluster.
        let rc = self.api.grid_ref_graphemes.call(
            &mut self.store,
            (
                r,
                sp(self.scratch, S_GRAPHEME),
                GRAPHEME_CAP as i32,
                sp(self.scratch, S_COUNT),
            ),
        )?;
        check("ghostty_grid_ref_graphemes", rc)?;
        let count = self.rd_u32(S_COUNT).min(GRAPHEME_CAP);
        let mut text = String::new();
        for i in 0..count {
            let cp = self.rd_u32(S_GRAPHEME + i * 4);
            text.push(char::from_u32(cp).unwrap_or(char::REPLACEMENT_CHARACTER));
        }

        // Style.
        self.wr(S_STYLE, &[0u8; STYLE_SIZE as usize]);
        let rc = self
            .api
            .grid_ref_style
            .call(&mut self.store, (r, sp(self.scratch, S_STYLE)))?;
        check("ghostty_grid_ref_style", rc)?;
        let flags = self.rd_u16(S_STYLE + 12);
        let mut style = Style {
            fg: self.style_color(S_STYLE),
            bg: self.style_color(S_STYLE + 4),
            underline_color: self.style_color(S_STYLE + 8),
            attributes: Attributes {
                bold: flags & FLAG_BOLD != 0,
                faint: flags & FLAG_FAINT != 0,
                italic: flags & FLAG_ITALIC != 0,
                blink: flags & FLAG_BLINK != 0,
                inverse: flags & FLAG_INVERSE != 0,
                invisible: flags & FLAG_INVISIBLE != 0,
                strikethrough: flags & FLAG_STRIKETHROUGH != 0,
                overline: flags & FLAG_OVERLINE != 0,
            },
            underline: match (flags & UNDERLINE_MASK) >> UNDERLINE_SHIFT {
                1 => Underline::Single,
                2 => Underline::Double,
                3 => Underline::Curly,
                4 => Underline::Dotted,
                5 => Underline::Dashed,
                _ => Underline::None,
            },
        };

        // Background-only cells (erased with a non-default background) carry
        // the colour in the cell content rather than in a style.
        match content {
            CONTENT_BG_COLOR_PALETTE => {
                style.bg = Color::Palette(self.cell_data(cell, CELL_DATA_COLOR_PALETTE)? as u8);
            }
            CONTENT_BG_COLOR_RGB => {
                let v = self.cell_data(cell, CELL_DATA_COLOR_RGB)?.to_le_bytes();
                style.bg = Color::Rgb(v[0], v[1], v[2]);
            }
            _ => {}
        }

        let width = match wide {
            WIDE_WIDE => CellWidth::Wide,
            WIDE_SPACER_TAIL => CellWidth::Continuation,
            // Narrow, and the spacer head that marks a wide character wrapped
            // to the next row: both are single, text-less or narrow cells.
            _ => CellWidth::Narrow,
        };
        Ok(Some(CellState { text, width, style }))
    }

    fn row_wrapped(&mut self, row: u16) -> wasmtime::Result<Option<bool>> {
        if !self.grid_ref(row, 0)? {
            return Ok(None);
        }
        let rc = self.api.grid_ref_row.call(
            &mut self.store,
            (sp(self.scratch, S_REF), sp(self.scratch, S_CELL)),
        )?;
        check("ghostty_grid_ref_row", rc)?;
        let row_val = self.rd_u64(S_CELL);
        self.wr(S_OUT, &[0u8; 16]);
        let rc = self.api.row_get.call(
            &mut self.store,
            (row_val as i64, ROW_DATA_WRAP, sp(self.scratch, S_OUT)),
        )?;
        check("ghostty_row_get(WRAP)", rc)?;
        Ok(Some(self.rd_u8(S_OUT) != 0))
    }

    fn mode(&mut self, mode: Mode) -> wasmtime::Result<Option<bool>> {
        let packed: u16 = match mode {
            Mode::Ansi(n) => (n & 0x7fff) | 0x8000,
            Mode::Dec(n) => n & 0x7fff,
        };
        let mut cfg = [0u8; MODE_CONFIG_SIZE as usize];
        cfg[0..2].copy_from_slice(&packed.to_le_bytes());
        self.wr(S_MODE, &cfg);
        let rc = self.api.terminal_get.call(
            &mut self.store,
            (self.terminal, DATA_MODE, sp(self.scratch, S_MODE)),
        )?;
        if rc != GHOSTTY_SUCCESS {
            return Ok(None);
        }
        Ok(Some(self.rd_u8(S_MODE + 2) != 0))
    }

    fn feed(&mut self, bytes: &[u8]) -> wasmtime::Result<()> {
        for chunk in bytes.chunks(FEED_CHUNK) {
            let len = i32::try_from(chunk.len())?;
            let ptr = self.api.alloc.call(&mut self.store, len)?;
            if ptr == 0 {
                return Err(wasmtime::format_err!("ghostty_wasm_alloc({len}) failed"));
            }
            self.memory
                .write(&mut self.store, ptr as u32 as usize, chunk)?;
            self.api
                .vt_write
                .call(&mut self.store, (self.terminal, ptr, len))?;
            self.api.free.call(&mut self.store, (ptr, len))?;
            // DECCOLM and friends may change the size inside the module; keep
            // the size callback's answer current.
            let live = self.live_size()?;
            self.store.data_mut().size = live;
        }
        Ok(())
    }

    fn live_size(&mut self) -> wasmtime::Result<Size> {
        let cols = self.get_u16(DATA_COLS)?;
        let rows = self.get_u16(DATA_ROWS)?;
        Ok(Size::new(cols, rows))
    }

    /// Reads a borrowed `GhosttyString` result (ptr u32 at 0, len u32 at 4).
    fn get_string(&mut self, data: i32) -> wasmtime::Result<String> {
        self.get(data)?;
        let ptr = self.rd_u32(S_OUT) as usize;
        let len = (self.rd_u32(S_OUT + 4) as usize).min(1 << 20);
        let mut buf = vec![0u8; len];
        if len > 0 {
            self.memory.read(&self.store, ptr, &mut buf)?;
        }
        Ok(String::from_utf8_lossy(&buf).into_owned())
    }

    fn get_usize(&mut self, data: i32) -> wasmtime::Result<usize> {
        self.get(data)?;
        Ok(self.rd_u32(S_OUT) as usize)
    }
}

impl Drop for GhosttyOracle {
    fn drop(&mut self) {
        let inner = self.inner.get_mut();
        let Inner {
            store,
            api,
            terminal,
            scratch,
            ..
        } = inner;
        // Best effort: the store is dropped right after, freeing everything.
        let _ = api.free.call(&mut *store, (*scratch, SCRATCH_LEN as i32));
        let _ = api.terminal_free.call(&mut *store, *terminal);
    }
}

/// A trap or API error inside the oracle is a harness fault, not an engine
/// divergence: stop loudly rather than produce a misleading report.
fn fault<T>(what: &str, r: wasmtime::Result<T>) -> T {
    match r {
        Ok(v) => v,
        Err(e) => panic!("oracle fault in {what}: {e:#}"),
    }
}

impl Engine for GhosttyOracle {
    fn name(&self) -> &str {
        &self.name
    }

    fn reset(&mut self) {
        let inner = self.inner.get_mut();
        let t = inner.terminal;
        fault("reset", inner.api.terminal_reset.call(&mut inner.store, t));
    }

    fn resize(&mut self, size: Size) {
        let size = Size::new(size.cols.max(1), size.rows.max(1));
        let inner = self.inner.get_mut();
        let t = inner.terminal;
        let rc = fault(
            "resize",
            inner.api.terminal_resize.call(
                &mut inner.store,
                (t, i32::from(size.cols), i32::from(size.rows), 1, 1),
            ),
        );
        fault("resize", check("ghostty_terminal_resize", rc));
        self.size = size;
        inner.store.data_mut().size = size;
    }

    fn feed(&mut self, bytes: &[u8]) {
        let inner = self.inner.get_mut();
        fault("feed", inner.feed(bytes));
        self.size = inner.store.data().size;
    }

    fn at_ground(&self) -> bool {
        fault(
            "at_ground",
            self.inner.borrow_mut().get_bool(DATA_VT_GROUND),
        )
    }

    fn take_replies(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.inner.get_mut().store.data_mut().replies)
    }

    fn size(&self) -> Size {
        self.size
    }

    fn cursor(&self) -> CursorState {
        let mut i = self.inner.borrow_mut();
        CursorState {
            col: fault("cursor", i.get_u16(DATA_CURSOR_X)),
            row: fault("cursor", i.get_u16(DATA_CURSOR_Y)),
            pending_wrap: fault("cursor", i.get_bool(DATA_CURSOR_PENDING_WRAP)),
            visible: fault("cursor", i.get_bool(DATA_CURSOR_VISIBLE)),
        }
    }

    fn active_screen(&self) -> Screen {
        match fault(
            "active_screen",
            self.inner.borrow_mut().get_i32(DATA_ACTIVE_SCREEN),
        ) {
            1 => Screen::Alternate,
            _ => Screen::Primary,
        }
    }

    fn mode(&self, mode: Mode) -> Option<bool> {
        fault("mode", self.inner.borrow_mut().mode(mode))
    }

    fn cell(&self, row: u16, col: u16) -> Option<CellState> {
        if row >= self.size.rows || col >= self.size.cols {
            return None;
        }
        fault("cell", self.inner.borrow_mut().cell(row, col))
    }

    fn row_wrapped(&self, row: u16) -> Option<bool> {
        if row >= self.size.rows {
            return None;
        }
        fault("row_wrapped", self.inner.borrow_mut().row_wrapped(row))
    }

    fn title(&self) -> Option<String> {
        Some(fault(
            "title",
            self.inner.borrow_mut().get_string(DATA_TITLE),
        ))
    }

    fn scrollback_len(&self) -> Option<usize> {
        Some(fault(
            "scrollback_len",
            self.inner.borrow_mut().get_usize(DATA_SCROLLBACK_ROWS),
        ))
    }
}

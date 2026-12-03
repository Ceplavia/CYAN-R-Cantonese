// SQLite access layer over the system winsqlite3.dll — mirrors ImeDatabase.
#![allow(dead_code)]

use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::Path;
use std::ptr;
use std::sync::Mutex;

use crate::globals;
use crate::variants::CharacterStandard;

const SQLITE_OK: c_int = 0;
const SQLITE_ROW: c_int = 100;
const SQLITE_DONE: c_int = 101;
const SQLITE_OPEN_READONLY: c_int = 0x00000001;
const SQLITE_OPEN_READWRITE: c_int = 0x00000002;
const SQLITE_OPEN_CREATE: c_int = 0x00000004;
const SQLITE_OPEN_FULLMUTEX: c_int = 0x00010000;
const SQLITE_TRANSIENT: isize = -1; // (sqlite3_destructor_type)-1

#[repr(C)]
struct Sqlite3 {
        _private: [u8; 0],
}

#[repr(C)]
struct Sqlite3Statement {
        _private: [u8; 0],
}

// raw-dylib: rustc generates the import stubs itself — no winsqlite3.lib
// needed, which keeps the i686 build working without SDK lib paths.
//
// IMPORTANT: "system" not "C" — Microsoft's winsqlite3.dll is built with
// /Gz (stdcall) on x86, so every export pops its own args. Declaring these
// as extern "C" (cdecl) makes the caller clean the stack a second time on
// i686, drifting ESP on every call and eventually returning into garbage.
// On x64 "system" == "C" so this is a no-op there.
// import_name_type="undecorated" (x86 only): winsqlite3 exports plain
// `sqlite3_*` names even though the functions are stdcall (it ships a .def
// file), so rustc must not emit the usual `_name@N` decorated imports.
// The attribute itself is rejected on other arches — gate with cfg_attr.
#[cfg_attr(target_arch = "x86", link(name = "winsqlite3", kind = "raw-dylib", import_name_type = "undecorated"))]
#[cfg_attr(not(target_arch = "x86"), link(name = "winsqlite3", kind = "raw-dylib"))]
unsafe extern "system" {
        fn sqlite3_open_v2(filename: *const c_char, database: *mut *mut Sqlite3, flags: c_int, vfs: *const c_char) -> c_int;
        fn sqlite3_close_v2(database: *mut Sqlite3) -> c_int;
        fn sqlite3_errmsg(database: *mut Sqlite3) -> *const c_char;
        fn sqlite3_prepare_v2(database: *mut Sqlite3, sql: *const c_char, byte_count: c_int, statement: *mut *mut Sqlite3Statement, tail: *mut *const c_char) -> c_int;
        fn sqlite3_step(statement: *mut Sqlite3Statement) -> c_int;
        fn sqlite3_finalize(statement: *mut Sqlite3Statement) -> c_int;
        fn sqlite3_reset(statement: *mut Sqlite3Statement) -> c_int;
        fn sqlite3_clear_bindings(statement: *mut Sqlite3Statement) -> c_int;
        fn sqlite3_bind_int64(statement: *mut Sqlite3Statement, index: c_int, value: i64) -> c_int;
        fn sqlite3_bind_text(statement: *mut Sqlite3Statement, index: c_int, value: *const c_char, byte_count: c_int, destructor: isize) -> c_int;
        fn sqlite3_column_int64(statement: *mut Sqlite3Statement, column: c_int) -> i64;
        fn sqlite3_column_int(statement: *mut Sqlite3Statement, column: c_int) -> c_int;
        fn sqlite3_column_text(statement: *mut Sqlite3Statement, column: c_int) -> *const u8;
        fn sqlite3_column_bytes(statement: *mut Sqlite3Statement, column: c_int) -> c_int;
        fn sqlite3_busy_timeout(database: *mut Sqlite3, ms: c_int) -> c_int;
        fn sqlite3_exec(
                database: *mut Sqlite3,
                sql: *const c_char,
                callback: Option<unsafe extern "system" fn(*mut c_void, c_int, *mut *mut c_char, *mut *mut c_char) -> c_int>,
                context: *mut c_void,
                error_message: *mut *mut c_char,
        ) -> c_int;
}

fn error_message(database: *mut Sqlite3) -> String {
        if database.is_null() {
                return "unknown SQLite error".to_owned();
        }
        let message = unsafe { sqlite3_errmsg(database) };
        if message.is_null() {
                return "unknown SQLite error".to_owned();
        }
        unsafe { CStr::from_ptr(message) }.to_string_lossy().into_owned()
}

/// Borrowed handle to a prepared statement (either owned by `Statement` or
/// pooled in `ImeDatabase::stmt_cache`).
pub struct StmtRef {
        database: *mut Sqlite3,
        raw: *mut Sqlite3Statement,
}

impl StmtRef {
        pub fn is_valid(&self) -> bool {
                !self.raw.is_null()
        }
        pub fn bind_i64(&self, index: c_int, value: i64) {
                unsafe {
                        sqlite3_bind_int64(self.raw, index, value);
                }
        }
        pub fn bind_text(&self, index: c_int, value: &str) {
                unsafe {
                        sqlite3_bind_text(self.raw, index, value.as_ptr().cast(), value.len() as c_int, SQLITE_TRANSIENT);
                }
        }
        pub fn reset(&self) {
                unsafe {
                        sqlite3_reset(self.raw);
                        sqlite3_clear_bindings(self.raw);
                }
        }
        /// Step once; returns true if a row is available.
        pub fn step(&self) -> bool {
                unsafe { sqlite3_step(self.raw) == SQLITE_ROW }
        }
        pub fn column_i64(&self, column: c_int) -> i64 {
                unsafe { sqlite3_column_int64(self.raw, column) }
        }
        pub fn column_int(&self, column: c_int) -> c_int {
                unsafe { sqlite3_column_int(self.raw, column) }
        }
        pub fn column_text(&self, column: c_int) -> String {
                unsafe {
                        let text = sqlite3_column_text(self.raw, column);
                        if text.is_null() {
                                return String::new();
                        }
                        let byte_count = sqlite3_column_bytes(self.raw, column);
                        if byte_count <= 0 {
                                return String::new();
                        }
                        let bytes = std::slice::from_raw_parts(text, byte_count as usize);
                        String::from_utf8_lossy(bytes).into_owned()
                }
        }
        pub fn error_message(&self) -> String {
                error_message(self.database)
        }
}

pub struct Statement {
        inner: StmtRef,
}

impl std::ops::Deref for Statement {
        type Target = StmtRef;
        fn deref(&self) -> &Self::Target {
                &self.inner
        }
}

impl Drop for Statement {
        fn drop(&mut self) {
                unsafe {
                        sqlite3_finalize(self.inner.raw);
                }
        }
}

// ---------------------------------------------------------------------
// Row types
// ---------------------------------------------------------------------

#[derive(Debug)]
pub struct LexiconRow {
        pub row_id: i64,
        pub word: String,
        pub romanization: String,
}

#[derive(Debug)]
pub struct SyllableRow {
        pub alias_code: i64,
        pub origin_code: i64,
        pub alias: String,
        pub origin: String,
}

#[derive(Debug)]
pub struct ShapeRow {
        pub row_id: i64,
        pub word: String,
        pub complex: i64,
}

#[derive(Debug)]
pub struct StructureRow {
        pub word: String,
        pub romanization: String,
}

#[derive(Debug)]
pub struct SymbolRow {
        pub row_id: i64,
        pub category: i32,
        pub unicode_version: i32,
        pub code_point: String,
        pub cantonese: String,
        pub romanization: String,
}

#[derive(Debug)]
pub struct PinyinSyllableRow {
        pub code: i64,
        pub syllable: String,
}

#[derive(Debug)]
pub struct MemoryRow {
        pub word: String,
        pub romanization: String,
        pub frequency: i64,
        pub latest: i64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CangjieVariant {
        Cangjie5,
        Cangjie3,
        Quick5,
        Quick3,
}

// ---------------------------------------------------------------------
// ImeDatabase
// ---------------------------------------------------------------------

struct RawStmt(*mut Sqlite3Statement);
unsafe impl Send for RawStmt {}

fn variant_cache_index(standard: CharacterStandard) -> Option<usize> {
        match standard {
                CharacterStandard::Inherited => Some(0),
                CharacterStandard::HongKong => Some(1),
                CharacterStandard::Taiwan => Some(2),
                CharacterStandard::PRCGeneral => Some(3),
                CharacterStandard::AncientBooksPublishing => Some(4),
                CharacterStandard::Mutilated => Some(5),
                _ => None,
        }
}

pub struct ImeDatabase {
        raw: *mut Sqlite3,
        stmt_cache: Mutex<HashMap<&'static str, RawStmt>>,
        variant_cache: Mutex<[Option<HashMap<u32, u32>>; 6]>,
}

impl ImeDatabase {
        fn new(raw: *mut Sqlite3) -> Self {
                Self {
                        raw,
                        stmt_cache: Mutex::new(HashMap::new()),
                        variant_cache: Mutex::new([None, None, None, None, None, None]),
                }
        }

        pub fn open(path: &Path) -> Option<Self> {
                globals::log(&format!("db::open {}", path.display()));
                let path_text = path.to_str()?;
                let c_path = CString::new(path_text).ok()?;
                let mut raw: *mut Sqlite3 = ptr::null_mut();
                globals::log("db::open before sqlite3_open_v2");
                let result = unsafe { sqlite3_open_v2(c_path.as_ptr(), &mut raw, SQLITE_OPEN_READONLY | SQLITE_OPEN_FULLMUTEX, ptr::null()) };
                globals::log(&format!("db::open result={result}"));
                if result != SQLITE_OK {
                        globals::log_error(&format!("ImeDatabase open failed ({result}): {}", error_message(raw)));
                        if !raw.is_null() {
                                unsafe {
                                        sqlite3_close_v2(raw);
                                }
                        }
                        return None;
                }
                let db = Self::new(raw);
                // Memory-map the file: reads become page faults served by the
                // shared OS page cache instead of read() syscalls. Cap to
                // 64 MB on 32-bit so we don't reserve 256 MB of VA space in
                // every x86 host process (ime.sqlite3 is ~56 MB).
                #[cfg(target_pointer_width = "32")]
                db.execute("PRAGMA mmap_size=67108864");
                #[cfg(not(target_pointer_width = "32"))]
                db.execute("PRAGMA mmap_size=268435456");
                db.execute("PRAGMA temp_store=MEMORY");
                Some(db)
        }

        pub fn open_default() -> Option<Self> {
                Self::open(&globals::default_database_path())
        }

        /// Open a read-write user database (for input memory).
        pub fn open_readwrite(path: &Path) -> Option<Self> {
                globals::log(&format!("db::open_rw {}", path.display()));
                let path_text = path.to_str()?;
                let c_path = CString::new(path_text).ok()?;
                let mut raw: *mut Sqlite3 = ptr::null_mut();
                globals::log("db::open_rw before open_v2");
                let result = unsafe {
                        sqlite3_open_v2(c_path.as_ptr(), &mut raw, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_FULLMUTEX, ptr::null())
                };
                globals::log(&format!("db::open_rw result={result} raw={:?}", raw));
                if result != SQLITE_OK {
                        if !raw.is_null() {
                                unsafe {
                                        sqlite3_close_v2(raw);
                                }
                        }
                        return None;
                }
                globals::log("db::open_rw before busy_timeout");
                unsafe {
                        sqlite3_busy_timeout(raw, 250);
                }
                let db = Self::new(raw);
                // WAL lets multiple injected processes read without blocking on
                // writers, and NORMAL sync avoids a full disk fsync on every
                // candidate selection in the host UI thread.
                db.execute("PRAGMA journal_mode=WAL;");
                db.execute("PRAGMA synchronous=NORMAL;");
                db.execute("PRAGMA temp_store=MEMORY;");
                globals::log("db::open_rw done");
                Some(db)
        }

        pub fn execute(&self, sql: &str) -> bool {
                let Ok(command) = CString::new(sql) else { return false };
                unsafe { sqlite3_exec(self.raw, command.as_ptr(), None, ptr::null_mut(), ptr::null_mut()) == SQLITE_OK }
        }

        fn prepare_raw(&self, sql: &str) -> Option<*mut Sqlite3Statement> {
                if self.raw.is_null() {
                        return None;
                }
                let mut raw: *mut Sqlite3Statement = ptr::null_mut();
                let result = unsafe { sqlite3_prepare_v2(self.raw, sql.as_ptr().cast(), sql.len() as c_int, &mut raw, ptr::null_mut()) };
                if result != SQLITE_OK || raw.is_null() {
                        globals::log_error(&format!("ImeDatabase prepare failed ({result}): {}", error_message(self.raw)));
                        return None;
                }
                Some(raw)
        }

        pub fn prepare(&self, sql: &str) -> Option<Statement> {
                let raw = self.prepare_raw(sql)?;
                Some(Statement {
                        inner: StmtRef { database: self.raw, raw },
                })
        }

        /// Reuse a compiled statement keyed by static SQL text. Holds the
        /// statement-pool mutex across bind/step/reset so concurrent callers
        /// never step the same statement simultaneously.
        pub fn with_cached_stmt<R>(&self, sql: &'static str, f: impl FnOnce(&StmtRef) -> R) -> Option<R> {
                let mut cache = self.stmt_cache.lock().unwrap_or_else(|e| e.into_inner());
                let raw = match cache.get(sql) {
                        Some(cached) => cached.0,
                        None => {
                                let raw = self.prepare_raw(sql)?;
                                cache.insert(sql, RawStmt(raw));
                                raw
                        }
                };
                let stmt = StmtRef { database: self.raw, raw };
                stmt.reset();
                let result = f(&stmt);
                stmt.reset();
                Some(result)
        }

        fn read_lexicon_rows(statement: &StmtRef) -> Vec<LexiconRow> {
                let mut rows = Vec::new();
                while statement.step() {
                        rows.push(LexiconRow {
                                row_id: statement.column_i64(0),
                                word: statement.column_text(1),
                                romanization: statement.column_text(2),
                        });
                }
                rows
        }

        fn read_shape_rows(statement: &StmtRef) -> Vec<ShapeRow> {
                let mut rows = Vec::new();
                while statement.step() {
                        rows.push(ShapeRow {
                                row_id: statement.column_i64(0),
                                word: statement.column_text(1),
                                complex: statement.column_i64(2),
                        });
                }
                rows
        }

        fn read_symbol_rows(statement: &StmtRef) -> Vec<SymbolRow> {
                let mut rows = Vec::new();
                while statement.step() {
                        rows.push(SymbolRow {
                                row_id: statement.column_i64(0),
                                category: statement.column_int(1),
                                unicode_version: statement.column_int(2),
                                code_point: statement.column_text(3),
                                cantonese: statement.column_text(4),
                                romanization: statement.column_text(5),
                        });
                }
                rows
        }

        fn normalize_limit(limit: i32) -> i64 {
                i64::from(if limit <= 0 { -1 } else { limit })
        }

        // -- lexicon ----------------------------------------------------

        pub fn query_lexicon_by_anchors(&self, anchors: i64, char_count: usize, limit: i32) -> Vec<LexiconRow> {
                self.with_cached_stmt(
                        "SELECT rowid, word, romanization FROM lexicon_core WHERE anchors = ? AND char_count = ? ORDER BY rowid LIMIT ?;",
                        |statement| {
                                statement.bind_i64(1, anchors);
                                statement.bind_i64(2, char_count as i64);
                                statement.bind_i64(3, Self::normalize_limit(limit));
                                Self::read_lexicon_rows(statement)
                        },
                )
                .unwrap_or_default()
        }

        pub fn query_lexicon_by_spell(&self, spell: i64, complexity: i64, limit: i32) -> Vec<LexiconRow> {
                self.with_cached_stmt(
                        "SELECT rowid, word, romanization FROM lexicon_core WHERE spell = ? AND complexity = ? ORDER BY rowid LIMIT ?;",
                        |statement| {
                                statement.bind_i64(1, spell);
                                statement.bind_i64(2, complexity);
                                statement.bind_i64(3, Self::normalize_limit(limit));
                                Self::read_lexicon_rows(statement)
                        },
                )
                .unwrap_or_default()
        }

        pub fn query_syllables(&self) -> Vec<SyllableRow> {
                let Some(statement) = self.prepare("SELECT alias_code, origin_code, alias, origin FROM syllable_core_table;") else {
                        return Vec::new();
                };
                let mut rows = Vec::new();
                while statement.step() {
                        rows.push(SyllableRow {
                                alias_code: statement.column_i64(0),
                                origin_code: statement.column_i64(1),
                                alias: statement.column_text(2),
                                origin: statement.column_text(3),
                        });
                }
                rows
        }

        // -- pinyin -----------------------------------------------------

        pub fn query_pinyin_by_spell(&self, spell: i64, complexity: i64, limit: i32) -> Vec<LexiconRow> {
                self.with_cached_stmt(
                        "SELECT rowid, word, romanization FROM pinyin_lexicon WHERE spell = ? AND complexity = ? ORDER BY rowid LIMIT ?;",
                        |statement| {
                                statement.bind_i64(1, spell);
                                statement.bind_i64(2, complexity);
                                statement.bind_i64(3, Self::normalize_limit(limit));
                                Self::read_lexicon_rows(statement)
                        },
                )
                .unwrap_or_default()
        }

        pub fn query_pinyin_by_anchors(&self, anchors: i64, char_count: usize, limit: i32) -> Vec<LexiconRow> {
                self.with_cached_stmt(
                        "SELECT rowid, word, romanization FROM pinyin_lexicon WHERE anchors = ? AND char_count = ? ORDER BY rowid LIMIT ?;",
                        |statement| {
                                statement.bind_i64(1, anchors);
                                statement.bind_i64(2, char_count as i64);
                                statement.bind_i64(3, Self::normalize_limit(limit));
                                Self::read_lexicon_rows(statement)
                        },
                )
                .unwrap_or_default()
        }

        pub fn query_pinyin_syllables(&self) -> Vec<PinyinSyllableRow> {
                let Some(statement) = self.prepare("SELECT code, syllable FROM syllable_pinyin_table ORDER BY code;") else {
                        return Vec::new();
                };
                let mut rows = Vec::new();
                while statement.step() {
                        rows.push(PinyinSyllableRow {
                                code: statement.column_i64(0),
                                syllable: statement.column_text(1),
                        });
                }
                rows
        }

        // -- cangjie / quick ----------------------------------------------

        fn cangjie_columns(variant: CangjieVariant) -> Option<(&'static str, &'static str)> {
                const C5_EXACT: &str = "SELECT rowid, word, c5complex FROM cangjie_table WHERE c5code = ? ORDER BY rowid;";
                const C5_PREFIX: &str =
                        "SELECT rowid, word, c5complex FROM cangjie_table WHERE cangjie5 GLOB ? ORDER BY c5complex ASC, rowid ASC LIMIT ?;";
                const C3_EXACT: &str = "SELECT rowid, word, c3complex FROM cangjie_table WHERE c3code = ? ORDER BY rowid;";
                const C3_PREFIX: &str =
                        "SELECT rowid, word, c3complex FROM cangjie_table WHERE cangjie3 GLOB ? ORDER BY c3complex ASC, rowid ASC LIMIT ?;";
                const Q5_EXACT: &str = "SELECT rowid, word, q5complex FROM quick_table WHERE q5code = ? ORDER BY rowid;";
                const Q5_PREFIX: &str =
                        "SELECT rowid, word, q5complex FROM quick_table WHERE quick5 GLOB ? ORDER BY q5complex ASC, rowid ASC LIMIT ?;";
                const Q3_EXACT: &str = "SELECT rowid, word, q3complex FROM quick_table WHERE q3code = ? ORDER BY rowid;";
                const Q3_PREFIX: &str =
                        "SELECT rowid, word, q3complex FROM quick_table WHERE quick3 GLOB ? ORDER BY q3complex ASC, rowid ASC LIMIT ?;";
                match variant {
                        CangjieVariant::Cangjie5 => Some((C5_EXACT, C5_PREFIX)),
                        CangjieVariant::Cangjie3 => Some((C3_EXACT, C3_PREFIX)),
                        CangjieVariant::Quick5 => Some((Q5_EXACT, Q5_PREFIX)),
                        CangjieVariant::Quick3 => Some((Q3_EXACT, Q3_PREFIX)),
                }
        }

        pub fn query_cangjie_by_exact_code(&self, variant: CangjieVariant, code: i64) -> Vec<ShapeRow> {
                if matches!(variant, CangjieVariant::Quick5 | CangjieVariant::Quick3) {
                        return self.query_quick_by_exact_code(variant, code);
                }
                let Some((exact_sql, _)) = Self::cangjie_columns(variant) else { return Vec::new() };
                self.with_cached_stmt(exact_sql, |statement| {
                        statement.bind_i64(1, code);
                        Self::read_shape_rows(statement)
                })
                .unwrap_or_default()
        }

        pub fn query_cangjie_by_prefix(&self, variant: CangjieVariant, prefix: &str, limit: i32) -> Vec<ShapeRow> {
                if matches!(variant, CangjieVariant::Quick5 | CangjieVariant::Quick3) {
                        return self.query_quick_by_prefix(variant, prefix, limit);
                }
                let Some((_, prefix_sql)) = Self::cangjie_columns(variant) else { return Vec::new() };
                self.with_cached_stmt(prefix_sql, |statement| {
                        statement.bind_text(1, &format!("{prefix}*"));
                        statement.bind_i64(2, Self::normalize_limit(limit));
                        Self::read_shape_rows(statement)
                })
                .unwrap_or_default()
        }

        pub fn query_quick_by_exact_code(&self, variant: CangjieVariant, code: i64) -> Vec<ShapeRow> {
                let sql = match variant {
                        CangjieVariant::Quick5 => "SELECT rowid, word, q5complex FROM quick_table WHERE q5code = ? ORDER BY rowid;",
                        CangjieVariant::Quick3 => "SELECT rowid, word, q3complex FROM quick_table WHERE q3code = ? ORDER BY rowid;",
                        _ => return Vec::new(),
                };
                self.with_cached_stmt(sql, |statement| {
                        statement.bind_i64(1, code);
                        Self::read_shape_rows(statement)
                })
                .unwrap_or_default()
        }

        pub fn query_quick_by_prefix(&self, variant: CangjieVariant, prefix: &str, limit: i32) -> Vec<ShapeRow> {
                let sql = match variant {
                        CangjieVariant::Quick5 => {
                                "SELECT rowid, word, q5complex FROM quick_table WHERE quick5 GLOB ? ORDER BY q5complex ASC, rowid ASC LIMIT ?;"
                        }
                        CangjieVariant::Quick3 => {
                                "SELECT rowid, word, q3complex FROM quick_table WHERE quick3 GLOB ? ORDER BY q3complex ASC, rowid ASC LIMIT ?;"
                        }
                        _ => return Vec::new(),
                };
                self.with_cached_stmt(sql, |statement| {
                        statement.bind_text(1, &format!("{prefix}*"));
                        statement.bind_i64(2, Self::normalize_limit(limit));
                        Self::read_shape_rows(statement)
                })
                .unwrap_or_default()
        }

        // -- stroke -----------------------------------------------------

        pub fn query_stroke_by_code(&self, code: i64, complex: i64) -> Vec<ShapeRow> {
                self.with_cached_stmt(
                        "SELECT rowid, word, complex FROM stroke_table WHERE code = ? AND complex = ? ORDER BY rowid;",
                        |statement| {
                                statement.bind_i64(1, code);
                                statement.bind_i64(2, complex);
                                Self::read_shape_rows(statement)
                        },
                )
                .unwrap_or_default()
        }

        pub fn query_stroke_by_pattern(&self, pattern: &str, is_like: bool, limit: i32) -> Vec<ShapeRow> {
                let sql = if is_like {
                        "SELECT rowid, word, complex FROM stroke_table WHERE stroke LIKE ? ORDER BY complex ASC, rowid ASC LIMIT ?;"
                } else {
                        "SELECT rowid, word, complex FROM stroke_table WHERE stroke GLOB ? ORDER BY complex ASC, rowid ASC LIMIT ?;"
                };
                self.with_cached_stmt(sql, |statement| {
                        statement.bind_text(1, pattern);
                        statement.bind_i64(2, Self::normalize_limit(limit));
                        Self::read_shape_rows(statement)
                })
                .unwrap_or_default()
        }

        // -- structure ---------------------------------------------------

        pub fn query_structure_by_spell(&self, spell: i64, complexity: i64, limit: i32) -> Vec<StructureRow> {
                self.with_cached_stmt(
                        "SELECT word, romanization FROM structure_table WHERE spell = ? AND complexity = ? ORDER BY rowid LIMIT ?;",
                        |statement| {
                                statement.bind_i64(1, spell);
                                statement.bind_i64(2, complexity);
                                statement.bind_i64(3, Self::normalize_limit(limit));
                                let mut rows = Vec::new();
                                while statement.step() {
                                        rows.push(StructureRow {
                                                word: statement.column_text(0),
                                                romanization: statement.column_text(1),
                                        });
                                }
                                rows
                        },
                )
                .unwrap_or_default()
        }

        // -- plain text / symbols / emoji ---------------------------------

        pub fn query_plain_texts_by_spell(&self, spell: i64, letter_count: usize) -> Vec<String> {
                self.with_cached_stmt(
                        "SELECT word FROM plain_text_table WHERE spell = ? AND letter_count = ? ORDER BY rowid;",
                        |statement| {
                                statement.bind_i64(1, spell);
                                statement.bind_i64(2, letter_count as i64);
                                let mut words = Vec::new();
                                while statement.step() {
                                        words.push(statement.column_text(0));
                                }
                                words
                        },
                )
                .unwrap_or_default()
        }

        pub fn query_symbols_by_spell(&self, spell: i64, complexity: i64) -> Vec<SymbolRow> {
                self.with_cached_stmt(
                        "SELECT rowid, category, unicode_version, code_point, cantonese, romanization FROM symbol_table WHERE spell = ? AND complexity = ? ORDER BY rowid;",
                        |statement| {
                                statement.bind_i64(1, spell);
                                statement.bind_i64(2, complexity);
                                Self::read_symbol_rows(statement)
                        },
                )
                .unwrap_or_default()
        }

        pub fn query_emoji_sequence(&self) -> Vec<SymbolRow> {
                self.with_cached_stmt(
                        "SELECT rowid, category, unicode_version, code_point, cantonese, romanization FROM symbol_table WHERE category > 0 AND category < 9 ORDER BY rowid;",
                        Self::read_symbol_rows,
                )
                .unwrap_or_default()
        }

        pub fn query_default_frequent_emojis(&self) -> Vec<SymbolRow> {
                self.with_cached_stmt(
                        "SELECT rowid, category, unicode_version, code_point, cantonese, romanization FROM symbol_table WHERE category = 0 ORDER BY rowid;",
                        Self::read_symbol_rows,
                )
                .unwrap_or_default()
        }

        pub fn query_emoji_skin_target(&self, source: &str) -> Option<String> {
                self.with_cached_stmt("SELECT target FROM emoji_skin_map WHERE source = ? LIMIT 1;", |statement| {
                        statement.bind_text(1, source);
                        statement.step().then(|| statement.column_text(0))
                })
                .flatten()
        }

        pub fn lookup_romanizations_for_word(&self, word: &str) -> Vec<String> {
                self.with_cached_stmt("SELECT romanization FROM lexicon_core WHERE word = ? ORDER BY rowid;", |statement| {
                        statement.bind_text(1, word);
                        let mut result = Vec::new();
                        while statement.step() {
                                result.push(statement.column_text(0));
                        }
                        result
                })
                .unwrap_or_default()
        }

        /// Lazily load an entire character-variant table into RAM once per
        /// database handle, eliminating per-character SQLite queries during
        /// candidate conversion.
        pub fn with_variant_map<R>(&self, standard: CharacterStandard, f: impl FnOnce(&HashMap<u32, u32>) -> R) -> Option<R> {
                let idx = variant_cache_index(standard)?;
                let mut cache = self.variant_cache.lock().unwrap_or_else(|e| e.into_inner());
                if cache[idx].is_none() {
                        let table = standard.variant_table_name();
                        let mut map = HashMap::new();
                        if !table.is_empty() {
                                let sql = format!("SELECT source, target FROM {table};");
                                if let Some(statement) = self.prepare(&sql) {
                                        while statement.step() {
                                                let source = statement.column_i64(0);
                                                let target = statement.column_i64(1);
                                                if (0..=0x10FFFF).contains(&source) && (0..=0x10FFFF).contains(&target) {
                                                        map.insert(source as u32, target as u32);
                                                }
                                        }
                                }
                        }
                        cache[idx] = Some(map);
                }
                cache[idx].as_ref().map(f)
        }

        pub fn query_variant_target(&self, standard: CharacterStandard, source: u32) -> Option<u32> {
                self.with_variant_map(standard, |map| map.get(&source).copied()).flatten()
        }
}

impl Drop for ImeDatabase {
        fn drop(&mut self) {
                if let Ok(mut cache) = self.stmt_cache.lock() {
                        for (_, stmt) in cache.drain() {
                                if !stmt.0.is_null() {
                                        unsafe {
                                                sqlite3_finalize(stmt.0);
                                        }
                                }
                        }
                }
                if !self.raw.is_null() {
                        unsafe {
                                sqlite3_close_v2(self.raw);
                        }
                        self.raw = ptr::null_mut();
                }
        }
}

unsafe impl Send for ImeDatabase {}
unsafe impl Sync for ImeDatabase {}

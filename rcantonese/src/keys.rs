// Key event sink + key handler dispatch — port of KeyEventSink.cpp,
// KeyHandler.cpp, KeyHandlerEditSession.cpp and KeyStateCategory.cpp.
#![allow(dead_code)]

use std::sync::Mutex;

use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::TextServices::*;
use windows::Win32::UI::WindowsAndMessaging::{CallNextHookEx, SetWindowsHookExW, UnhookWindowsHookEx, HHOOK, WH_KEYBOARD};

use crate::candidate::CandidateListPresenter;
use crate::compartment::Compartment;
use crate::composition;
use crate::globals;
use crate::keytable::*;
use crate::processor::{CandidateItem, Processor};
use crate::service::ServiceState;
use crate::types::VirtualInputKey;

// ---------------------------------------------------------------------
// Sink-level helpers (no edit session required)
// ---------------------------------------------------------------------

fn thread_compartment(state: &ServiceState, guid: GUID) -> Compartment {
        let unknown: Option<IUnknown> = state.thread_mgr.as_ref().and_then(|tm| tm.cast().ok());
        Compartment::new(&unknown.unwrap(), state.client_id, guid)
}

pub(crate) fn is_keyboard_disabled(state: &ServiceState) -> bool {
        thread_compartment(state, GUID_COMPARTMENT_KEYBOARD_DISABLED)
                .get_bool()
                .unwrap_or(false)
}

pub(crate) fn is_keyboard_open(state: &ServiceState) -> bool {
        thread_compartment(state, GUID_COMPARTMENT_KEYBOARD_OPENCLOSE)
                .get_bool()
                .unwrap_or(true)
}

thread_local! {
        /// Last character that landed in the document or passed through to
        /// the app — the fallback for `prev_doc_char` on synthetic text
        /// stores (bridge/IMM32 hosts like Telegram can't read the doc back).
        static LAST_OUTPUT_CHAR: std::cell::Cell<Option<u16>> = const { std::cell::Cell::new(None) };
}

/// Committed text reached the document — remember its final char.
pub(crate) fn note_output_text(text: &[u16]) {
        LAST_OUTPUT_CHAR.with(|c| c.set(text.last().copied()));
}

/// A key we didn't handle reached the app — the app sees `wch` (or nothing
/// printable, which clears the run).
pub(crate) fn note_unhandled_key(wch: u16) {
        LAST_OUTPUT_CHAR.with(|c| c.set(if (0x20..=0x7e).contains(&wch) { Some(wch) } else { None }));
}

/// The caret context changed (focus moved, a key was eaten before its
/// handler ran) — the remembered char is no longer adjacent.
pub(crate) fn clear_output_char() {
        LAST_OUTPUT_CHAR.with(|c| c.set(None));
}

fn last_output_was_ascii_digit() -> bool {
        LAST_OUTPUT_CHAR
                .with(|c| c.get())
                .is_some_and(|c| (u16::from(b'0')..=u16::from(b'9')).contains(&c))
}

fn is_ascii_or_fullwidth_digit(c: u16) -> bool {
        (u16::from(b'0')..=u16::from(b'9')).contains(&c) || (0xFF10..=0xFF19).contains(&c)
}

/// Whether Caps Lock is toggled on — the IME treats it as English mode:
/// keys pass through untouched and the mode indicator shows "A".
pub(crate) fn caps_lock_on() -> bool {
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CAPITAL};
        unsafe { GetKeyState(VK_CAPITAL.0 as i32) & 1 != 0 }
}

/// Previous caps-lock state — drives the mode-indicator update on transition.
static CAPS_WAS_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Port of _ConvertVirtualKey — map the key event to a character.
pub(crate) fn convert_virtual_key(wparam: usize, lparam: isize) -> (u32, u16) {
        let code = wparam as u32;
        if code == crate::keytable::VK_PACKET {
                // VK_PACKET carries the character in lParam's low word.
                return (code, (lparam as u32 & 0xFFFF) as u16);
        }
        // Translate every key — ToUnicode returns 0 for modifiers and other
        // non-character keys, which is what marks a key as "printable" for
        // the finalize-before-passthrough logic. Flag 4 keeps it from
        // mutating keyboard state (dead-key chains etc).
        let scancode = ((lparam as u32) & 0x00FF0000) >> 16;
        let mut buf = [0u16; 4];
        let keyboard = [0u8; 256];
        unsafe {
                let count = ToUnicode(code, scancode, Some(&keyboard), &mut buf, 4);
                if count > 0 {
                        return (code, buf[0]);
                }
        }
        (code, 0)
}

/// Log the first alphanumeric passthrough per process — tells apart "keys
/// arrive but we drop them" (closed/disabled) from "keys never offered".
fn log_passthrough_once(reason: &str, code: u32) {
        // Only alphanumerics — modifiers/hotkeys pass through legitimately.
        if !(0x30..=0x5a).contains(&code) && !(0x60..=0x6f).contains(&code) {
                return;
        }
        static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                globals::log_error(&format!("passthrough {reason} vk=0x{code:02x}"));
        }
}

/// Port of _TestKeyDown — returns Some(state, code, wch) when the key will be eaten.
pub fn test_key(
        state: &mut ServiceState,
        _pic: &ITfContext,
        wparam: usize,
        lparam: isize,
        is_key_down: bool,
) -> Option<(KeystrokeState, u32, u16)> {
        globals::update_modifiers(wparam, lparam);
        let (code, wch) = convert_virtual_key(wparam, lparam);
        // Caps Lock = English mode: refresh the mode icon on transitions,
        // commit any live composition, and let keys pass through untouched.
        let caps = caps_lock_on();
        if CAPS_WAS_ON.swap(caps, std::sync::atomic::Ordering::Relaxed) != caps {
                crate::tray::update_mode(is_keyboard_open(state) && !caps);
                // Caps isn't a compartment change — the langbar icon won't
                // refresh on its own, so poke it (deferred — we're inside a
                // key dispatch).
                crate::langbar::post_refresh_all();
        }
        if caps {
                if is_key_down {
                        globals::log(&format!("caps on: pass code={code:#04x} composing={}", state.is_composing()));
                }
                if is_key_down && (state.is_composing() || state.candidate_presenter.is_some()) {
                        return Some((
                                KeystrokeState {
                                        category: KeystrokeCategory::Composing,
                                        function: KeystrokeFunction::FinalizeTextStore,
                                },
                                code,
                                wch,
                        ));
                }
                return None;
        }
        if code == 0 || code == u32::MAX {
                return None;
        }
        if is_keyboard_disabled(state) {
                log_passthrough_once("disabled", code);
                return None;
        }
        if !is_key_down {
                return None; // key-up only matters for preserved keys
        }
        // Options menu — port of IsOptionsShortcut / _optionsMode. The hotkey
        // list comes from settings.toml (`options_menu_keys`, default Ctrl+`);
        // it works in ABC mode too so the mode can be switched back.
        // Checked before the Win-key bailout: the Start menu keeps the
        // Windows key logically down, which used to drop Ctrl+` entirely.
        let modifiers = globals::modifiers_value();
        let hotkeys = state.processor.as_ref().map(|arc| {
                arc.lock().unwrap_or_else(|e| e.into_inner()).settings.options_menu_keys.clone()
        });
        let options_hotkey = hotkeys
                .unwrap_or_default()
                .iter()
                .any(|&(vk, m)| vk == code && hotkey_mods_match(modifiers, m));
        if code == 0xC0 || options_hotkey {
                globals::log(&format!(
                        "options check: code={code:#04x} mods={modifiers:#06x} hotkey={options_hotkey} keys={:?}",
                        state.processor.as_ref().map(|p| p.lock().unwrap_or_else(|e| e.into_inner()).settings.options_menu_keys.clone())
                ));
        }
        if options_hotkey {
                return Some((
                        KeystrokeState {
                                category: KeystrokeCategory::Candidate,
                                function: KeystrokeFunction::ToggleOptions,
                        },
                        code,
                        wch,
                ));
        }
        if state.candidate_mode == CandidateMode::Options {
                // While the menu is open every key is eaten: digits select,
                // arrows move, anything else closes it.
                let function = match code {
                        0x30..=0x39 | 0x60..=0x69 if globals::check_modifiers(modifiers, 0) => KeystrokeFunction::SelectByNumber,
                        crate::keytable::VK_UP => KeystrokeFunction::MoveUp,
                        crate::keytable::VK_DOWN => KeystrokeFunction::MoveDown,
                        _ => KeystrokeFunction::Cancel,
                };
                return Some((KeystrokeState { category: KeystrokeCategory::Candidate, function }, code, wch));
        }
        // Never eat keys while a Windows key is held — TF_MOD has no WIN bit,
        // so query the OS directly or Win+D/Win+E/etc. get swallowed as
        // plain letters. The options hotkey is already handled above.
        unsafe {
                let lwin = GetAsyncKeyState(windows::Win32::UI::Input::KeyboardAndMouse::VK_LWIN.0 as i32);
                let rwin = GetAsyncKeyState(windows::Win32::UI::Input::KeyboardAndMouse::VK_RWIN.0 as i32);
                if ((lwin | rwin) as u16 & 0x8000) != 0 {
                        return None;
                }
        }
        if !is_keyboard_open(state) {
                // ABC mode — let everything through
                log_passthrough_once("closed", code);
                state.composition_reading_code.clear();
                return None;
        }
        let Some(processor) = state.processor.clone() else { return None };
        let processor = processor.lock().unwrap_or_else(|e| e.into_inner());

        // Punctuation fallback — port of _IsKeyEaten. A key that is both a
        // punctuation key and an input key (apostrophe) stays an input key.
        let modifiers = globals::modifiers_value();
        let is_no_modifier = globals::check_modifiers(modifiers, 0);
        let is_shifting = globals::check_modifiers(modifiers, globals::TF_MOD_SHIFT);
        // Unshifted "`" is a composition starter (pinyin prefix / symbol
        // list via the bare-"`" fallback) — keep it off the punctuation
        // path. Shifted "`" still opens the ~ symbol list.
        let punctuation_key = if is_shifting || (is_no_modifier && code != crate::keytable::VK_OEM_3) {
                crate::punctuation::PunctuationKey::for_virtual_key(code)
        } else {
                None
        };
        let should_handle_punctuation = punctuation_key.map(|k| k.should_handle(is_shifting)).unwrap_or(false);
        let is_unshifted_apostrophe = should_handle_punctuation
                && !is_shifting
                && code == windows::Win32::UI::Input::KeyboardAndMouse::VK_OEM_7.0 as u32;

        // "/x" symbol query — while the slash punctuation list is in query
        // mode, letters/digits extend the query instead of selecting.
        if state.candidate_mode == CandidateMode::Punctuation && is_no_modifier {
                if let Some(query) = &state.symbol_query {
                        let is_letter = (0x41u32..=0x5a).contains(&code);
                        // A digit on the bare slash menu starts the numeral
                        // query (/2 → variants); after a letter/digit query is
                        // open, digits select from the list.
                        let is_query_digit = (0x30u32..=0x39).contains(&code) && query.is_empty();
                        if code == crate::keytable::VK_BACK {
                                // Backspace on the bare "/" cancels the whole
                                // composition so the placeholder can be deleted.
                                let function = if query.is_empty() {
                                        KeystrokeFunction::Cancel
                                } else {
                                        KeystrokeFunction::SymbolQuery
                                };
                                return Some((
                                        KeystrokeState {
                                                category: KeystrokeCategory::Candidate,
                                                function,
                                        },
                                        code,
                                        wch,
                                ));
                        }
                        if is_letter || is_query_digit {
                                return Some((
                                        KeystrokeState {
                                                category: KeystrokeCategory::Candidate,
                                                function: KeystrokeFunction::SymbolQuery,
                                        },
                                        code,
                                        wch,
                                ));
                        }
                }
        }

        let mut key_state = KeystrokeState::NONE;
        let needed = processor.keys.is_virtual_key_need(
                code,
                wch,
                state.is_composing(),
                state.candidate_mode,
                processor.current_reverse_lookup_method(),
                &mut key_state,
        );
        if needed {
                let is_syllable_separator = is_unshifted_apostrophe && key_state.function == KeystrokeFunction::Input;
                if !should_handle_punctuation || is_syllable_separator {
                        globals::log(&format!("test_key: eat code={code:#04x} wch={wch:#06x} cat={:?} func={:?}", key_state.category, key_state.function));
                        return Some((key_state, code, wch));
                }
                // `-` `=` `[` `]` page a reading candidate list. On the
                // punctuation menu they are symbols: "[" then "]" must commit
                // the selected 「 and open the "]" list, not turn the page.
                if state.candidate_mode != CandidateMode::Punctuation
                        && !is_shifting
                        && matches!(key_state.function, KeystrokeFunction::MovePageUp | KeystrokeFunction::MovePageDown)
                {
                        return Some((key_state, code, wch));
                }
        }
        // Punctuation must win over the finalize-and-emit fallback below: a
        // punct key while composing commits the selected candidate and appends
        // the (possibly full-width) symbol — "neihou," -> "你好，" — whereas
        // the fallback would commit the raw reading plus the ASCII char.
        if should_handle_punctuation {
                return Some((
                        KeystrokeState {
                                category: KeystrokeCategory::Composing,
                                function: KeystrokeFunction::PunctuationKey,
                        },
                        code,
                        wch,
                ));
        }
        if key_state.category == KeystrokeCategory::InvokeCompositionEditSession {
                // Unhandled printable key while a composition is open — the
                // app must not receive it inside the live composition range
                // (the insert lands at a scrambled offset, e.g. "imm"+3+2
                // coming out as "2imm3"). Eat it here: the handler finalizes
                // the composition first, then emits the char itself.
                globals::log(&format!("test_key: eat-for-finalize code={code:#04x} wch={wch:#06x}"));
                return Some((key_state, code, wch));
        }
        // Full-width character form conversion (only outside candidate lists).
        if state.candidate_mode == CandidateMode::None
                && (0x20u16..=0x7e).contains(&wch)
                && thread_compartment(state, globals::GUID_COMPARTMENT_CHARACTER_FORM)
                        .get_bool()
                        .unwrap_or(false)
        {
                return Some((
                        KeystrokeState {
                                category: KeystrokeCategory::Composing,
                                function: KeystrokeFunction::CharacterForm,
                        },
                        code,
                        wch,
                ));
        }
        None
}

/// Port of _InvokeKeyHandler — run the handler inside an edit session.
pub fn invoke_key_handler(
        service: &IUnknown,
        client_id: u32,
        processor: std::sync::Arc<Mutex<Processor>>,
        context: &ITfContext,
        code: u32,
        wch: u16,
        key_state: KeystrokeState,
) -> Result<()> {
        let is_shifting = globals::modifiers_value() & globals::TF_MOD_ALLSHIFT != 0;
        // For non-input keys the table lookup fails; handlers only inspect the
        // key when the dispatch function is Input, so a sentinel is fine.
        let input_key = VirtualInputKey::for_key_code(code).unwrap_or(VirtualInputKey {
                character: '\0',
                text: "",
                code: -1,
                key_code: code,
        });
        composition::request_edit_session(
                service,
                context,
                client_id,
                TF_ES_ASYNCDONTCARE | TF_ES_READWRITE,
                Box::new(move |state, ec, context| {
                        key_state_handler(
                                state,
                                processor.clone(),
                                ec,
                                context,
                                code,
                                wch,
                                is_shifting,
                                input_key,
                                key_state,
                        )
                }),
        )
}

/// Port of CKeyStateCategory::KeyStateHandler — dispatch by category/function.
fn key_state_handler(
        state: &mut ServiceState,
        processor: std::sync::Arc<Mutex<Processor>>,
        ec: u32,
        context: &ITfContext,
        code: u32,
        wch: u16,
        is_shifting: bool,
        input_key: VirtualInputKey,
        key_state: KeystrokeState,
) -> Result<()> {
        use KeystrokeCategory as C;
        use KeystrokeFunction as F;
        match (key_state.category, key_state.function) {
                (_, F::ToggleOptions) => handle_options_toggle(state, ec, context),
                (C::Candidate, F::SelectByNumber) if state.candidate_mode == CandidateMode::Options => {
                        handle_options_select(state, ec, context, code)
                }
                (C::Candidate, F::Cancel) if state.candidate_mode == CandidateMode::Options => handle_options_close(state, ec, context),
                (C::Composing, F::Input) => handle_composition_input(state, processor, ec, context, input_key, is_shifting),
                (C::Composing, F::FinalizeTextstoreAndInput) => {
                        handle_composition_finalize(state, ec, context, false)?;
                        handle_composition_input(state, processor, ec, context, input_key, is_shifting)
                }
                (C::Composing, F::FinalizeTextStore) => {
                        if code == crate::keytable::VK_SPACE && is_shifting {
                                // Shift+Space types a literal space: finalize the
                                // raw composition first, then emit a space char
                                // (full-width 0x3000 when char form is full).
                                handle_composition_finalize_raw(state, ec, context)?;
                                let full = thread_compartment(state, globals::GUID_COMPARTMENT_CHARACTER_FORM)
                                        .get_bool()
                                        .unwrap_or(false);
                                let space = if full { 0x3000u16 } else { 0x20u16 };
                                composition::add_char_and_finalize(ec, context, &[space])
                        } else if code == crate::keytable::VK_RETURN || code == crate::keytable::VK_SPACE {
                                handle_composition_finalize_raw(state, ec, context)
                        } else {
                                handle_composition_finalize(state, ec, context, false)
                        }
                }
                (C::Composing, F::FinalizeCandidateListAndInput) => {
                        handle_composition_finalize(state, ec, context, true)?;
                        handle_composition_input(state, processor, ec, context, input_key, is_shifting)
                }
                (C::Composing, F::FinalizeCandidateList) => handle_composition_finalize(state, ec, context, true),
                (C::Composing, F::Convert) => handle_composition_convert(state, ec, context),
                (C::InvokeCompositionEditSession, F::FinalizeTextStore)
                | (C::InvokeCompositionEditSession, F::FinalizeTextstoreAndInput) => {
                        // Unhandled printable key while composing — commit the
                        // composition first, then emit the char. Without this
                        // the app receives the char inside the live
                        // composition range and the text scrambles
                        // (e.g. "imm"+3+2 came out "2imm3").
                        if state.is_composing() {
                                handle_composition_finalize_raw(state, ec, context)?;
                        }
                        if wch != 0 {
                                let full = (0x20u16..=0x7e).contains(&wch)
                                        && thread_compartment(state, globals::GUID_COMPARTMENT_CHARACTER_FORM)
                                                .get_bool()
                                                .unwrap_or(false);
                                let ch = if full && wch == 0x20 { 0x3000u16 } else if full { wch + 0xFEE0 } else { wch };
                                composition::add_char_and_finalize(ec, context, &[ch])?;
                        }
                        Ok(())
                }
                (C::Composing, F::Cancel) => handle_cancel(state, ec, context),
                (C::Composing, F::Backspace) => handle_composition_backspace(state, ec, context),
                (C::Composing, f) if is_arrow_function(f) => handle_composition_arrow_key(state, ec, context, f),
                (C::Composing, F::CharacterForm) => handle_composition_character_form(state, ec, context, wch),
                (C::Composing, F::PunctuationKey) => handle_punctuation_key(state, ec, context, code, is_shifting),

                (C::Candidate, F::FinalizeCandidateList) => handle_candidate_finalize(state, processor, ec, context),
                (C::Candidate, F::FinalizeCandidateListAndInput) => {
                        handle_candidate_finalize(state, processor.clone(), ec, context)?;
                        handle_composition_input(state, processor, ec, context, input_key, is_shifting)
                }
                (C::Candidate, F::Convert) => handle_candidate_worker(state, ec, context),
                (C::Candidate, F::Cancel) => handle_cancel(state, ec, context),
                (C::Candidate, f) if is_arrow_function(f) => {
                        if let Some(p) = &state.candidate_presenter {
                                p.advise_ui_changed_by_arrow_key(f);
                        }
                        Ok(())
                }
                (C::Candidate, F::SelectByNumber) => handle_candidate_select_by_number(state, processor, ec, context, code),
                (C::Candidate, F::SymbolQuery) => handle_symbol_query(state, ec, context, code),
                (C::Candidate, F::ForgetCandidate) => handle_candidate_forget(state, processor, ec, context),

                (C::Phrase, F::FinalizeCandidateList) => handle_phrase_finalize(state, ec, context),
                (C::Phrase, F::Cancel) => handle_cancel(state, ec, context),
                (C::Phrase, f) if is_arrow_function(f) => {
                        if let Some(p) = &state.candidate_presenter {
                                p.advise_ui_changed_by_arrow_key(f);
                        }
                        Ok(())
                }
                (C::Phrase, F::SelectByNumber) => handle_phrase_select_by_number(state, processor, ec, context, code),
                _ => Err(Error::from_hresult(E_INVALIDARG)),
        }
}

fn is_arrow_function(f: KeystrokeFunction) -> bool {
        use KeystrokeFunction::*;
        matches!(
                f,
                MoveLeft | MoveRight | MoveUp | MoveDown | MovePageUp | MovePageDown | MovePageTop | MovePageBottom
        )
}

// ---------------------------------------------------------------------
// Composition handlers — port of KeyHandler.cpp
// ---------------------------------------------------------------------

fn handle_composition_input(
        state: &mut ServiceState,
        processor: std::sync::Arc<Mutex<Processor>>,
        ec: u32,
        context: &ITfContext,
        input_key: VirtualInputKey,
        is_shifting: bool,
) -> Result<()> {
        if state.candidate_presenter.is_some() && state.candidate_mode != CandidateMode::Incremental {
                handle_composition_finalize(state, ec, context, false)?;
        }

        let mut started = false;
        if !state.is_composing() {
                let Some(sink) = state.self_iunknown.clone() else { return Err(Error::from_hresult(E_UNEXPECTED)) };
                if let Err(e) = composition::start_composition(state, ec, context, &sink) {
                        processor.lock().unwrap_or_else(|p| p.into_inner()).clear_input_keys();
                        return Err(e);
                }
                started = true;
        }
        if state.composition.is_none() {
                processor.lock().unwrap_or_else(|p| p.into_inner()).clear_input_keys();
                return Err(Error::from_hresult(E_UNEXPECTED));
        }

        // is the insertion point covered by the composition?
        let mut selection = [TF_SELECTION::default()];
        let mut fetched = 0u32;
        unsafe {
                if context
                        .GetSelection(ec, TF_DEFAULT_SELECTION, &mut selection, &mut fetched)
                        .is_err()
                        || fetched != 1
                {
                        if started {
                                processor.lock().unwrap_or_else(|p| p.into_inner()).clear_input_keys();
                                composition::terminate_composition(state, ec, context, false);
                        }
                        return Err(Error::from_hresult(E_FAIL));
                }
        }
        let comp_range = unsafe { state.composition.as_ref().ok_or(E_UNEXPECTED)?.GetRange() }?;
        let sel_range = unsafe { std::mem::ManuallyDrop::take(&mut selection[0].range) }.ok_or(E_POINTER)?;
        let covered = composition::is_range_covered(ec, &sel_range, &comp_range);
        if !covered {
                if started {
                        processor.lock().unwrap_or_else(|p| p.into_inner()).clear_input_keys();
                        composition::terminate_composition(state, ec, context, false);
                }
                return Ok(());
        }

        processor
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .add_input_key(input_key, is_shifting);
        handle_composition_input_worker(state, processor, ec, context)
}

/// Port of _HandleCompositionInputWorker.
fn handle_composition_input_worker(
        state: &mut ServiceState,
        processor: std::sync::Arc<Mutex<Processor>>,
        ec: u32,
        context: &ITfContext,
) -> Result<()> {
        let (reading, candidates) = {
                let mut p = processor.lock().unwrap_or_else(|e| e.into_inner());
                let reading = p.reading_string().unwrap_or_default();
                let candidates = p.candidate_list();
                (reading, candidates)
        };
        globals::log(&format!("input_worker: reading={reading:?} candidates={}", candidates.len()));

        let reading_wide: Vec<u16> = reading.encode_utf16().collect();
        composition::add_composing_and_char(state, ec, context, &reading_wide)?;

        if !candidates.is_empty() {
                create_and_start_candidate(state, &processor, ec, context)?;
                if let Some(presenter) = &state.candidate_presenter {
                        presenter.set_text(candidates);
                }
        } else if let Some(presenter) = state.candidate_presenter.take() {
                presenter.end();
                state.candidate_mode = CandidateMode::None;
                state.symbol_query = None;
        }
        Ok(())
}

/// Port of _CreateAndStartCandidate.
fn create_and_start_candidate(
        state: &mut ServiceState,
        processor: &std::sync::Arc<Mutex<Processor>>,
        ec: u32,
        context: &ITfContext,
) -> Result<()> {
        if (state.candidate_mode == CandidateMode::Phrase || state.candidate_mode == CandidateMode::None)
                && state.candidate_presenter.is_some()
        {
                if let Some(presenter) = state.candidate_presenter.take() {
                        presenter.end();
                }
                state.candidate_mode = CandidateMode::None;
        }

        if state.candidate_presenter.is_none() {
                let service = state.self_iunknown.clone().ok_or(E_UNEXPECTED)?;
                let page_size = processor
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .keys
                        .candidate_list_index_range()
                        .len()
                        .max(1);
                let presenter: ComObject<CandidateListPresenter> =
                        CandidateListPresenter::new(&service, page_size, false).into();
                state.candidate_mode = CandidateMode::Incremental;

                let doc_mgr = unsafe { context.GetDocumentMgr()? };
                let range = unsafe { state.composition.as_ref().ok_or(E_UNEXPECTED)?.GetRange()? };
                let Some(thread_mgr) = state.thread_mgr.clone() else {
                        return Err(Error::from_hresult(E_UNEXPECTED));
                };
                if let Err(e) = CandidateListPresenter::start(&presenter, state.client_id, &thread_mgr, &doc_mgr, context, ec, &range) {
                        globals::log_error(&format!("candidate start failed: {e:?}"));
                        presenter.end();
                        state.candidate_mode = CandidateMode::None;
                        state.symbol_query = None;
                        return Err(e);
                }
                globals::log("candidate presenter started");
                state.candidate_presenter = Some(presenter);
        }
        Ok(())
}

/// Port of _HandleComplete.
fn handle_complete(state: &mut ServiceState, ec: u32, context: &ITfContext) -> Result<()> {
        composition::delete_candidate_list(state, false, Some(context));
        composition::terminate_composition(state, ec, context, false);
        Ok(())
}

/// Port of _HandleCancel.
fn handle_cancel(state: &mut ServiceState, ec: u32, context: &ITfContext) -> Result<()> {
        // remove dummy text in the composition range
        if let Some(composition) = &state.composition {
                if let Ok(range) = unsafe { composition.GetRange() } {
                        unsafe {
                                let _ = range.SetText(ec, 0, &[]);
                        }
                }
        }
        composition::delete_candidate_list(state, false, Some(context));
        composition::terminate_composition(state, ec, context, false);
        Ok(())
}

/// Port of _HandleCompositionFinalize.
fn handle_composition_finalize(state: &mut ServiceState, ec: u32, context: &ITfContext, is_candidate_list: bool) -> Result<()> {
        if is_candidate_list {
                if let Some(presenter) = &state.candidate_presenter {
                        let candidate = presenter.selected_candidate_string();
                        let index = presenter.selected_candidate_index();
                        if let Some(text) = candidate {
                                if !text.is_empty() {
                                        let wide: Vec<u16> = text.encode_utf16().collect();
                                        composition::add_composing_and_char(state, ec, context, &wide)?;
                                        if state.candidate_mode != CandidateMode::Punctuation {
                                                if let (Some(index), Some(processor)) = (index, state.processor.clone()) {
                                                        processor
                                                                .lock()
                                                                .unwrap_or_else(|p| p.into_inner())
                                                                .commit_selected_candidate_for_memory(index);
                                                }
                                        }
                                }
                        }
                }
        } else if state.is_composing() {
                let mut selection = [TF_SELECTION::default()];
                let mut fetched = 0u32;
                unsafe {
                        if context
                                .GetSelection(ec, TF_DEFAULT_SELECTION, &mut selection, &mut fetched)
                                .is_err()
                                || fetched != 1
                        {
                                return Err(Error::from_hresult(S_FALSE));
                        }
                }
                if let Some(composition_obj) = state.composition.clone() {
                        if let Ok(comp_range) = unsafe { composition_obj.GetRange() } {
                                let sel_range = unsafe { std::mem::ManuallyDrop::take(&mut selection[0].range) }.ok_or(E_POINTER)?;
                                if composition::is_range_covered(ec, &sel_range, &comp_range) {
                                        composition::end_composition(state, context);
                                }
                        }
                }
        }
        handle_cancel(state, ec, context)
}

/// Port of _HandleCompositionFinalizeRaw.
pub(crate) fn handle_composition_finalize_raw(state: &mut ServiceState, ec: u32, context: &ITfContext) -> Result<()> {
        let Some(processor) = state.processor.clone() else {
                return Err(Error::from_hresult(S_FALSE));
        };
        let raw = processor.lock().unwrap_or_else(|p| p.into_inner()).raw_input_text();
        if raw.is_empty() {
                return handle_cancel(state, ec, context);
        }
        let wide: Vec<u16> = raw.encode_utf16().collect();
        if state.is_composing() {
                composition::add_composing_and_char(state, ec, context, &wide)?;
        } else {
                composition::add_char_and_finalize(ec, context, &wide)?;
        }
        handle_complete(state, ec, context)
}

/// Port of _HandleCompositionConvert.
fn handle_composition_convert(state: &mut ServiceState, ec: u32, context: &ITfContext) -> Result<()> {
        let Some(processor) = state.processor.clone() else { return Ok(()) };
        let candidates = processor.lock().unwrap_or_else(|p| p.into_inner()).candidate_list();
        if candidates.is_empty() {
                return Ok(());
        }
        if let Some(presenter) = state.candidate_presenter.take() {
                presenter.end();
                state.candidate_mode = CandidateMode::None;
                state.symbol_query = None;
        }
        let service = state.self_iunknown.clone().ok_or(E_UNEXPECTED)?;
        let page_size = processor
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .keys
                .candidate_list_index_range()
                .len()
                .max(1);
        let presenter: ComObject<CandidateListPresenter> =
                CandidateListPresenter::new(&service, page_size, false).into();
        state.candidate_mode = CandidateMode::Original;
        let doc_mgr = unsafe { context.GetDocumentMgr()? };
        let Some(composition_obj) = state.composition.clone() else {
                return Err(Error::from_hresult(E_UNEXPECTED));
        };
        let range = unsafe { composition_obj.GetRange()? };
        let Some(thread_mgr) = state.thread_mgr.clone() else {
                return Err(Error::from_hresult(E_UNEXPECTED));
        };
        CandidateListPresenter::start(&presenter, state.client_id, &thread_mgr, &doc_mgr, context, ec, &range)?;
        presenter.set_text(candidates);
        state.candidate_presenter = Some(presenter);
        Ok(())
}

/// Port of _HandleCompositionBackspace.
fn handle_composition_backspace(state: &mut ServiceState, ec: u32, context: &ITfContext) -> Result<()> {
        if !state.is_composing() {
                return Ok(());
        }
        let mut selection = [TF_SELECTION::default()];
        let mut fetched = 0u32;
        unsafe {
                if context
                        .GetSelection(ec, TF_DEFAULT_SELECTION, &mut selection, &mut fetched)
                        .is_err()
                        || fetched != 1
                {
                        return Err(Error::from_hresult(S_FALSE));
                }
        }
        if let Some(composition_obj) = state.composition.clone() {
                if let Ok(comp_range) = unsafe { composition_obj.GetRange() } {
                        let sel_range = unsafe { std::mem::ManuallyDrop::take(&mut selection[0].range) }.ok_or(E_POINTER)?;
                        if !composition::is_range_covered(ec, &sel_range, &comp_range) {
                                return Ok(());
                        }
                }
        }
        let Some(processor) = state.processor.clone() else { return Ok(()) };
        let count = processor.lock().unwrap_or_else(|p| p.into_inner()).input_key_count();
        if count > 0 {
                processor
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .remove_input_key(count - 1);
                if processor.lock().unwrap_or_else(|p| p.into_inner()).input_key_count() > 0 {
                        handle_composition_input_worker(state, processor, ec, context)?;
                } else {
                        handle_cancel(state, ec, context)?;
                }
        }
        Ok(())
}

/// Port of _HandleCompositionArrowKey.
fn handle_composition_arrow_key(state: &mut ServiceState, ec: u32, context: &ITfContext, function: KeystrokeFunction) -> Result<()> {
        let mut selection = [TF_SELECTION::default()];
        let mut fetched = 0u32;
        unsafe {
                if context
                        .GetSelection(ec, TF_DEFAULT_SELECTION, &mut selection, &mut fetched)
                        .is_err()
                        || fetched != 1
                {
                        return Ok(());
                }
        }
        if let Some(presenter) = &state.candidate_presenter {
                presenter.advise_ui_changed_by_arrow_key(function);
        }
        unsafe {
                let _ = context.SetSelection(ec, &selection);
        }
        Ok(())
}

// ---------------------------------------------------------------------
// Punctuation — port of _HandlePunctuationKey / _FinalizeBeforePunctuation /
// _StartPunctuationCandidateList
// ---------------------------------------------------------------------

fn handle_punctuation_key(state: &mut ServiceState, ec: u32, context: &ITfContext, code: u32, is_shifting: bool) -> Result<()> {
        let is_cantonese = thread_compartment(state, globals::GUID_COMPARTMENT_PUNCTUATION_FORM)
                .get_bool()
                .unwrap_or(true);
        // punctuation::decide — instant symbols commit directly, and "."
        // after an ASCII digit stays half-width. Synthetic stores (bridge
        // hosts) can't be read back — fall back to the last char we emitted.
        let prev_is_digit = match prev_doc_char(ec, context) {
                Some(c) if is_ascii_or_fullwidth_digit(c) => true,
                // A real non-digit in the document wins ("3a." stays "。").
                // Some(0) is either the start of the document or a store
                // that refuses to move (WeChat). The latter still has the
                // digit we just passed through.
                Some(c) if c != 0 => false,
                _ => last_output_was_ascii_digit(),
        };
        let action = crate::punctuation::decide(code, is_shifting, is_cantonese, prev_is_digit);
        match action {
                crate::punctuation::PunctAction::Pass => return Err(Error::from_hresult(E_INVALIDARG)),
                _ => {}
        }
        finalize_before_punctuation(state, ec, context)?;
        match action {
                crate::punctuation::PunctAction::Commit(output) => {
                        let wide: Vec<u16> = output.encode_utf16().collect();
                        composition::add_char_and_finalize(ec, context, &wide)
                }
                crate::punctuation::PunctAction::OpenList(key) => {
                        start_punctuation_candidate_list(state, ec, context, key, is_shifting)
                }
                crate::punctuation::PunctAction::Pass => Err(Error::from_hresult(E_INVALIDARG)),
        }
}

/// The document character right before the caret. `None` means the store
/// can't be read (synthetic/bridge contexts); `Some(0)` means the caret is
/// at the start of the document — there is no previous char.
fn prev_doc_char(ec: u32, context: &ITfContext) -> Option<u16> {
        unsafe {
                let mut selection = [TF_SELECTION::default()];
                let mut fetched = 0u32;
                if context
                        .GetSelection(ec, TF_DEFAULT_SELECTION, &mut selection, &mut fetched)
                        .is_err()
                        || fetched == 0
                {
                        return None;
                }
                let Some(sel_range) = std::mem::ManuallyDrop::take(&mut selection[0].range) else {
                        return None;
                };
                let prev = sel_range.Clone().ok()?;
                let mut moved = 0i32;
                if prev.ShiftStart(ec, -1, &mut moved, std::ptr::null()).is_err() {
                        return None;
                }
                if moved == 0 {
                        return Some(0);
                }
                let mut buf = [0u16; 1];
                let mut got = 0u32;
                if prev.GetText(ec, 0, &mut buf, &mut got).is_err() || got == 0 {
                        return None;
                }
                Some(buf[0])
        }
}

fn finalize_before_punctuation(state: &mut ServiceState, ec: u32, context: &ITfContext) -> Result<()> {
        if state.candidate_presenter.is_some() && state.candidate_mode != CandidateMode::None {
                if let Some(presenter) = &state.candidate_presenter {
                        let text = presenter.selected_candidate_string();
                        let index = presenter.selected_candidate_index();
                        if let Some(text) = text.filter(|t| !t.is_empty()) {
                                let wide: Vec<u16> = text.encode_utf16().collect();
                                composition::add_composing_and_char(state, ec, context, &wide)?;
                                if state.candidate_mode != CandidateMode::Punctuation {
                                        if let (Some(index), Some(processor)) = (index, state.processor.clone()) {
                                                processor
                                                        .lock()
                                                        .unwrap_or_else(|p| p.into_inner())
                                                        .commit_selected_candidate_for_memory(index);
                                        }
                                }
                        }
                }
                return handle_complete(state, ec, context);
        }
        if state.is_composing() {
                return handle_composition_finalize_raw(state, ec, context);
        }
        Ok(())
}

fn start_punctuation_candidate_list(
        state: &mut ServiceState,
        ec: u32,
        context: &ITfContext,
        key: &'static crate::punctuation::PunctuationKey,
        is_shifting: bool,
) -> Result<()> {
        let symbols = key.symbols(is_shifting);
        if symbols.is_empty() {
                return Err(Error::from_hresult(S_FALSE));
        }
        let sink = state.self_iunknown.clone().ok_or(E_UNEXPECTED)?;
        composition::start_composition(state, ec, context, &sink)?;

        let placeholder: Vec<u16> = key.text(is_shifting).encode_utf16().collect();
        if let Err(e) = composition::add_composing_and_char(state, ec, context, &placeholder) {
                let _ = handle_cancel(state, ec, context);
                return Err(e);
        }

        let page_size = state
                .processor
                .as_ref()
                .map(|p| p.lock().unwrap_or_else(|x| x.into_inner()).keys.candidate_list_index_range().len().max(1))
                .unwrap_or(7);
        let presenter: ComObject<CandidateListPresenter> =
                CandidateListPresenter::new(&sink, page_size, false).into();
        state.candidate_mode = CandidateMode::Punctuation;

        let doc_mgr = unsafe { context.GetDocumentMgr()? };
        let range = unsafe { state.composition.as_ref().ok_or(E_UNEXPECTED)?.GetRange()? };
        let Some(thread_mgr) = state.thread_mgr.clone() else {
                return Err(Error::from_hresult(E_UNEXPECTED));
        };
        if let Err(e) = CandidateListPresenter::start(&presenter, state.client_id, &thread_mgr, &doc_mgr, context, ec, &range) {
                let _ = handle_cancel(state, ec, context);
                return Err(e);
        }

        let items: Vec<CandidateItem> = symbols
                .iter()
                .map(|symbol| CandidateItem {
                        text: symbol.text.to_string(),
                        comment: match (symbol.comment, symbol.secondary_comment) {
                                (Some(a), Some(b)) => format!("{} {}", a, b),
                                (Some(a), None) => a.to_string(),
                                _ => String::new(),
                        },
                        input_count: 0,
                        separator: false,
                })
                .collect();
        presenter.set_text(items);
        state.candidate_presenter = Some(presenter);
        // "/" enables the rime-style query: /2 → numeral variants,
        // /nei → single characters by jyutping.
        let is_slash = key.key_code == windows::Win32::UI::Input::KeyboardAndMouse::VK_OEM_2.0 as u32;
        state.symbol_query = if is_slash && !is_shifting { Some(String::new()) } else { None };
        Ok(())
}

/// "/x" query editing — port extension inspired by rime-cantonese.
/// Letters extend a jyutping lookup, the first digit picks numeral variants,
/// Backspace pops. Rebuilds the punctuation candidate list in place.
fn handle_symbol_query(
        state: &mut ServiceState,
        ec: u32,
        context: &ITfContext,
        code: u32,
) -> Result<()> {
        {
                let Some(query) = &mut state.symbol_query else { return Ok(()) };
                if code == crate::keytable::VK_BACK {
                        query.pop();
                } else if let Some(ch) = char::from_u32(code) {
                        query.push(ch.to_ascii_lowercase());
                }
        }
        let query = state.symbol_query.clone().unwrap_or_default();

        let items: Vec<CandidateItem> = if query.is_empty() {
                crate::punctuation::slash_key().symbols(false)
                        .iter()
                        .map(|symbol| CandidateItem {
                                text: symbol.text.to_string(),
                                comment: match (symbol.comment, symbol.secondary_comment) {
                                        (Some(a), Some(b)) => format!("{} {}", a, b),
                                        (Some(a), None) => a.to_string(),
                                        _ => String::new(),
                                },
                                input_count: 0,
                        separator: false,
                        })
                        .collect()
        } else if query.chars().all(|c| c.is_ascii_digit()) {
                crate::punctuation::numeral_variants(query.chars().last().unwrap_or('0'))
                        .iter()
                        .map(|symbol| CandidateItem {
                                text: symbol.text.to_string(),
                                comment: match (symbol.comment, symbol.secondary_comment) {
                                        (Some(a), Some(b)) => format!("{} {}", a, b),
                                        (Some(a), None) => a.to_string(),
                                        _ => String::new(),
                                },
                                input_count: 0,
                        separator: false,
                        })
                        .collect()
        } else {
                // Letter query — accented/diacritic variants (rime-cantonese
                // style: /a → ā á ǎ à â ä …). Extra letters are ignored.
                let letter = query.chars().next().unwrap_or_default();
                crate::punctuation::letter_variants(letter)
                        .iter()
                        .map(|symbol| CandidateItem {
                                text: symbol.text.to_string(),
                                comment: match (symbol.comment, symbol.secondary_comment) {
                                        (Some(a), Some(b)) => format!("{} {}", a, b),
                                        (Some(a), None) => a.to_string(),
                                        _ => String::new(),
                                },
                                input_count: 0,
                        separator: false,
                        })
                        .collect()
        };

        // Update the composition text to "/" + query.
        let reading = format!("/{query}");
        let wide: Vec<u16> = reading.encode_utf16().collect();
        composition::add_composing_and_char(state, ec, context, &wide)?;

        if let Some(presenter) = &state.candidate_presenter {
                presenter.set_text(items);
        }
        Ok(())
}

/// Port of _HandleCompositionCharacterForm — commit the full-width character.
fn handle_composition_character_form(state: &mut ServiceState, ec: u32, context: &ITfContext, wch: u16) -> Result<()> {
        let full = if wch == 0x20 { 0x3000u16 } else { wch + 0xFEE0 };
        composition::add_char_and_finalize(ec, context, &[full])?;
        handle_cancel(state, ec, context)
}

// ---------------------------------------------------------------------
// Options menu — port of _optionsMode / ToggleOptionsMode / _BuildOptionsRows.
// A candidate-window menu toggled by Ctrl+`: digits select, Esc closes.
// ---------------------------------------------------------------------

/// Port of _BuildOptionsRows — rows come from the candview model.
fn options_rows(processor: &std::sync::Arc<Mutex<Processor>>) -> Vec<CandidateItem> {
        let p = processor.lock().unwrap_or_else(|e| e.into_inner());
        crate::candview::options_rows(&p.settings)
                .into_iter()
                .map(|r| CandidateItem {
                        text: r.text,
                        comment: r.comment,
                        input_count: 0,
                        separator: r.separator,
                })
                .collect()
}

struct OptionsTip {
        service: IUnknown,
        client_id: u32,
        thread_mgr: ITfThreadMgr,
}

thread_local! {
        static OPTIONS_TIP: std::cell::RefCell<Option<OptionsTip>> = const { std::cell::RefCell::new(None) };
        static OPTIONS_HOOK: std::cell::Cell<HHOOK> = const { std::cell::Cell::new(HHOOK(std::ptr::null_mut())) };
        static OPTIONS_HOOK_KEYS: std::cell::RefCell<Vec<(u32, u32)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// See every options hotkey in Start and Sticky Notes, including a bare F4.
/// Those hosts eat the key before the key sink. `mods` is the `TF_MOD_*` mask;
/// zero means the key alone.
pub(crate) fn set_options_hook_keys(keys: Vec<(u32, u32)>) {
        OPTIONS_HOOK_KEYS.with(|slot| *slot.borrow_mut() = keys);
}

pub(crate) fn install_options_hook(service: IUnknown, client_id: u32, thread_mgr: ITfThreadMgr, keys: Vec<(u32, u32)>) {
        set_options_hook_keys(keys);
        OPTIONS_TIP.with(|tip| {
                *tip.borrow_mut() = Some(OptionsTip { service, client_id, thread_mgr });
        });
        OPTIONS_HOOK.with(|slot| {
                if !slot.get().is_invalid() {
                        return;
                }
                if let Ok(hook) = unsafe {
                        SetWindowsHookExW(WH_KEYBOARD, Some(options_kb_proc), Some(globals::dll_instance()), GetCurrentThreadId())
                } {
                        slot.set(hook);
                }
        });
}

pub(crate) fn remove_options_hook() {
        OPTIONS_HOOK.with(|slot| {
                let hook = slot.replace(HHOOK(std::ptr::null_mut()));
                if !hook.is_invalid() {
                        unsafe {
                                let _ = UnhookWindowsHookEx(hook);
                        }
                }
        });
        OPTIONS_TIP.with(|tip| *tip.borrow_mut() = None);
        OPTIONS_HOOK_KEYS.with(|slot| slot.borrow_mut().clear());
}

unsafe extern "system" fn options_kb_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code >= 0 {
                let vk = (wparam.0 & 0xff) as u32;
                let bits = lparam.0 as u32;
                let key_up = bits & 0x8000_0000 != 0;
                let repeat = bits & 0x4000_0000 != 0;
                let matched = OPTIONS_HOOK_KEYS.with(|slot| {
                        slot.borrow().iter().any(|&(want_vk, mods)| vk == want_vk && hotkey_mods_match(0, mods))
                });
                if !key_up && !repeat && matched {
                        crate::tray::post_options_menu();
                }
        }
        unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// Hook delivery: open the menu on whatever document currently has focus.
pub(crate) fn open_options_from_focus() {
        let Some(tip) = OPTIONS_TIP.with(|tip| tip.borrow().as_ref().map(|t| OptionsTip {
                service: t.service.clone(),
                client_id: t.client_id,
                thread_mgr: t.thread_mgr.clone(),
        })) else {
                return;
        };
        let Ok(doc) = (unsafe { tip.thread_mgr.GetFocus() }) else { return };
        let Ok(context) = (unsafe { doc.GetTop() }) else { return };
        let _ = composition::request_edit_session(
                &tip.service,
                &context,
                tip.client_id,
                TF_ES_ASYNCDONTCARE | TF_ES_READWRITE,
                Box::new(|state, ec, context| handle_options_toggle(state, ec, context)),
        );
}

/// A bare key such as F4 must not consult the modifier bitmap. Start leaves
/// the Windows key logically down, and a stuck Ctrl bit would make F4 miss
/// while Ctrl+` (which expects Ctrl) still matches.
fn hotkey_mods_match(current: u32, expected: u32) -> bool {
        let expected = expected & !globals::TF_MOD_ON_KEYUP;
        if expected == 0 {
                let down = |vk: i32| unsafe { GetAsyncKeyState(vk) as u16 & 0x8000 != 0 };
                return !down(0x11) && !down(0x10) && !down(0x12);
        }
        globals::check_modifiers(current, expected)
}

/// The same physical press can arrive through the key sink and the thread
/// hook. Ignore the second one. A later, separate press still toggles.
fn options_edge() -> bool {
        use std::sync::atomic::{AtomicU64, Ordering};
        static LAST: AtomicU64 = AtomicU64::new(0);
        let now = unsafe { windows::Win32::System::SystemInformation::GetTickCount64() };
        let prev = LAST.load(Ordering::Relaxed);
        if now.wrapping_sub(prev) <= 250 {
                return false;
        }
        LAST.compare_exchange(prev, now, Ordering::Relaxed, Ordering::Relaxed).is_ok()
}

/// Port of ToggleOptionsMode.
pub(crate) fn handle_options_toggle(state: &mut ServiceState, ec: u32, context: &ITfContext) -> Result<()> {
        if !options_edge() {
                return Ok(());
        }
        if state.candidate_mode == CandidateMode::Options {
                return handle_options_close(state, ec, context);
        }
        let Some(processor) = state.processor.clone() else {
                globals::log("options toggle: no processor");
                return Err(Error::from_hresult(E_UNEXPECTED));
        };
        let items = options_rows(&processor);
        let page = items.len().max(1);
        if let Some(presenter) = &state.candidate_presenter {
                // A composition's candidate list is showing — swap in the
                // options rows; closing restores the candidates. One update,
                // not a clear to zero rows: Start dismisses the UI on a
                // count of 0 and does not bring it back.
                presenter.set_text_paged(items, page);
                state.candidate_mode = CandidateMode::Options;
                globals::log("options toggle: swapped into existing presenter");
                return Ok(());
        }
        // Standalone presenter anchored at the caret — port of _StartOptions.
        let mut selection = [TF_SELECTION::default()];
        let mut fetched = 0u32;
        let range = if unsafe { context.GetSelection(ec, TF_DEFAULT_SELECTION, &mut selection, &mut fetched) }.is_ok() && fetched == 1 {
                unsafe { std::mem::ManuallyDrop::take(&mut selection[0].range) }.ok_or(E_POINTER)?
        } else {
                // Start and Sticky Notes sometimes report no selection until
                // the first composition. The insert point is still the caret.
                composition::insert_at_selection(ec, context, &[])?
        };
        let sink = state.self_iunknown.clone().ok_or(E_UNEXPECTED)?;
        let doc_mgr = unsafe { context.GetDocumentMgr()? };
        let Some(thread_mgr) = state.thread_mgr.clone() else {
                globals::log("options toggle: no thread_mgr");
                return Err(Error::from_hresult(E_UNEXPECTED));
        };
        let presenter: ComObject<CandidateListPresenter> = CandidateListPresenter::new(&sink, 10, false).into();
        if let Err(e) = CandidateListPresenter::start(&presenter, state.client_id, &thread_mgr, &doc_mgr, context, ec, &range) {
                globals::log_error(&format!("options toggle: presenter start failed {e:?}"));
                presenter.end();
                return Err(e);
        }
        presenter.set_text_paged(items, page);
        state.candidate_presenter = Some(presenter);
        state.candidate_mode = CandidateMode::Options;
        globals::log("options toggle: standalone presenter shown");
        Ok(())
}

/// Close the menu. A live composition keeps the same UI element and just
/// puts the candidate page back — EndUIElement + a new Begin while FFXIV is
/// still reading the menu crashes the game.
fn handle_options_close(state: &mut ServiceState, ec: u32, context: &ITfContext) -> Result<()> {
        let composing = state.is_composing();
        if composing {
                if let (Some(presenter), Some(processor)) = (state.candidate_presenter.clone(), state.processor.clone()) {
                        state.candidate_mode = CandidateMode::Incremental;
                        let (reading, candidates) = {
                                let mut p = processor.lock().unwrap_or_else(|e| e.into_inner());
                                let reading = p.reading_string().unwrap_or_default();
                                let candidates = p.candidate_list();
                                (reading, candidates)
                        };
                        let reading_wide: Vec<u16> = reading.encode_utf16().collect();
                        composition::add_composing_and_char(state, ec, context, &reading_wide)?;
                        if candidates.is_empty() {
                                presenter.end();
                                state.candidate_presenter = None;
                                state.candidate_mode = CandidateMode::None;
                        } else {
                                presenter.set_text(candidates);
                        }
                        return Ok(());
                }
        }
        if let Some(presenter) = state.candidate_presenter.take() {
                presenter.end();
        }
        state.candidate_mode = CandidateMode::None;
        Ok(())
}

/// Port of _ApplyOptionsSelection — digit → selectable row, then close.
fn handle_options_select(state: &mut ServiceState, ec: u32, context: &ITfContext, code: u32) -> Result<()> {
        let Some(processor) = state.processor.clone() else {
                return Err(Error::from_hresult(E_UNEXPECTED));
        };
        let Some(pos) = candidate_index_from_code(&processor, code) else {
                return Err(Error::from_hresult(S_FALSE));
        };
        apply_options_choice(state, ec, context, crate::candview::options_choice(pos))
}

/// Game UIs pick a row by calling Finalize on the highlighted index, not by
/// sending a digit. `index` is the visual row (separators included).
pub(crate) fn handle_options_finalize(state: &mut ServiceState, ec: u32, context: &ITfContext, index: usize) -> Result<()> {
        if state.candidate_mode != CandidateMode::Options {
                return Ok(());
        }
        let Some(processor) = state.processor.clone() else {
                return Ok(());
        };
        let choice = {
                let p = processor.lock().unwrap_or_else(|e| e.into_inner());
                let rows = crate::candview::options_rows(&p.settings);
                if rows.get(index).map(|r| r.separator).unwrap_or(true) {
                        return Ok(());
                }
                let pos = rows.iter().take(index).filter(|r| !r.separator).count();
                crate::candview::options_choice(pos)
        };
        apply_options_choice(state, ec, context, choice)
}

fn apply_options_choice(
        state: &mut ServiceState,
        ec: u32,
        context: &ITfContext,
        choice: Option<crate::candview::OptionsChoice>,
) -> Result<()> {
        let Some(choice) = choice else {
                return Ok(());
        };
        let Some(processor) = state.processor.clone() else {
                return Err(Error::from_hresult(E_UNEXPECTED));
        };
        let Some(thread_mgr) = state.thread_mgr.clone() else {
                return Err(Error::from_hresult(E_UNEXPECTED));
        };
        {
                let mut p = processor.lock().unwrap_or_else(|e| e.into_inner());
                match choice {
                        crate::candview::OptionsChoice::Variant(v) => {
                                p.set_character_variant(v);
                        }
                        crate::candview::OptionsChoice::Form(f) => {
                                p.set_character_form(f, &thread_mgr);
                        }
                        crate::candview::OptionsChoice::Punct(pf) => {
                                p.set_punctuation_form(pf, &thread_mgr);
                        }
                }
        }
        handle_options_close(state, ec, context)
}

// ---------------------------------------------------------------------
// Candidate handlers — port of CandidateListUIPresenter.cpp key handlers
// ---------------------------------------------------------------------

fn handle_candidate_finalize(state: &mut ServiceState, processor: std::sync::Arc<Mutex<Processor>>, ec: u32, context: &ITfContext) -> Result<()> {
        if let Some(presenter) = &state.candidate_presenter {
                let text = presenter.selected_candidate_string();
                let input_count = presenter.selected_input_count();
                let index = presenter.selected_candidate_index();
                if let Some(text) = text.filter(|t| !t.is_empty()) {
                        // incremental finalize: if the candidate consumed only part
                        // of the input, continue composing with the tail keys.
                        if state.candidate_mode == CandidateMode::Incremental && input_count > 0 {
                                let tail = processor
                                        .lock()
                                        .unwrap_or_else(|p| p.into_inner())
                                        .candidate_tail_input_events(input_count);
                                if !tail.is_empty() {
                                        return incremental_finalize(state, processor, ec, context, text, index, tail);
                                }
                        }
                        let wide: Vec<u16> = text.encode_utf16().collect();
                        composition::add_composing_and_char(state, ec, context, &wide)?;
                        if state.candidate_mode != CandidateMode::Punctuation {
                                if let Some(index) = index {
                                        processor
                                                .lock()
                                                .unwrap_or_else(|p| p.into_inner())
                                                .commit_selected_candidate_for_memory(index);
                                }
                        }
                }
        }
        handle_complete(state, ec, context)
}

/// Port of _HandleIncrementalCandidateFinalize.
fn incremental_finalize(
        state: &mut ServiceState,
        processor: std::sync::Arc<Mutex<Processor>>,
        ec: u32,
        context: &ITfContext,
        text: String,
        index: Option<u32>,
        tail_events: Vec<crate::types::BasicInputEvent>,
) -> Result<()> {
        let wide: Vec<u16> = text.encode_utf16().collect();
        composition::add_composing_and_char(state, ec, context, &wide)?;
        if let Some(index) = index {
                processor
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .append_selected_candidate_for_memory(index);
        }
        if let Some(presenter) = state.candidate_presenter.take() {
                presenter.end();
        }
        state.candidate_mode = CandidateMode::None;
        state.symbol_query = None;
        composition::terminate_composition(state, ec, context, false);

        processor
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .set_input_events(tail_events);
        let sink = state.self_iunknown.clone().ok_or(E_UNEXPECTED)?;
        if let Err(e) = composition::start_composition(state, ec, context, &sink) {
                processor.lock().unwrap_or_else(|p| p.into_inner()).clear_input_keys();
                return Err(e);
        }
        handle_composition_input_worker(state, processor, ec, context)
}

/// Port of _HandleCandidateConvert → _HandleCandidateWorker.
fn handle_candidate_worker(state: &mut ServiceState, ec: u32, context: &ITfContext) -> Result<()> {
        let Some(presenter) = &state.candidate_presenter else {
                if state.candidate_mode == CandidateMode::Incremental {
                        return handle_composition_finalize_raw(state, ec, context);
                }
                return Ok(());
        };
        let Some(text) = presenter.selected_candidate_string() else {
                if state.candidate_mode == CandidateMode::Incremental {
                        return handle_composition_finalize_raw(state, ec, context);
                }
                return Err(Error::from_hresult(S_FALSE));
        };
        let _ = text;
        // Upstream would build a phrase candidate list here; it is always empty,
        // so fall through to finalize.
        handle_candidate_finalize(state, state.processor.clone().ok_or(E_FAIL)?, ec, context)
}

/// Port of _HandleCandidateSelectByNumber.
fn handle_candidate_select_by_number(
        state: &mut ServiceState,
        processor: std::sync::Arc<Mutex<Processor>>,
        ec: u32,
        context: &ITfContext,
        code: u32,
) -> Result<()> {
        let Some(pos) = candidate_index_from_code(&processor, code) else {
                return Err(Error::from_hresult(S_FALSE));
        };
        if let Some(presenter) = &state.candidate_presenter {
                if presenter.set_selection_in_page(pos) {
                        return handle_candidate_worker(state, ec, context);
                }
        }
        Err(Error::from_hresult(S_FALSE))
}

/// Port of _HandleCandidateForget.
fn handle_candidate_forget(state: &mut ServiceState, processor: std::sync::Arc<Mutex<Processor>>, ec: u32, context: &ITfContext) -> Result<()> {
        let Some(presenter) = &state.candidate_presenter else {
                return Err(Error::from_hresult(S_FALSE));
        };
        let Some(index) = presenter.selected_candidate_index() else {
                return Err(Error::from_hresult(S_FALSE));
        };
        let forgot = processor
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .forget_candidate_from_memory(index);
        if !forgot {
                return Err(Error::from_hresult(S_FALSE));
        }
        handle_composition_input_worker(state, processor, ec, context)
}

/// Port of _HandlePhraseFinalize.
fn handle_phrase_finalize(state: &mut ServiceState, ec: u32, context: &ITfContext) -> Result<()> {
        if let Some(presenter) = &state.candidate_presenter {
                if let Some(text) = presenter.selected_candidate_string().filter(|t| !t.is_empty()) {
                        let wide: Vec<u16> = text.encode_utf16().collect();
                        composition::add_char_and_finalize(ec, context, &wide)?;
                }
        }
        handle_complete(state, ec, context)
}

/// Port of _HandlePhraseSelectByNumber.
fn handle_phrase_select_by_number(
        state: &mut ServiceState,
        processor: std::sync::Arc<Mutex<Processor>>,
        ec: u32,
        context: &ITfContext,
        code: u32,
) -> Result<()> {
        let Some(pos) = candidate_index_from_code(&processor, code) else {
                return Err(Error::from_hresult(S_FALSE));
        };
        if let Some(presenter) = &state.candidate_presenter {
                if presenter.set_selection_in_page(pos) {
                        return handle_phrase_finalize(state, ec, context);
                }
        }
        Err(Error::from_hresult(S_FALSE))
}

/// Port of CCandidateRange::GetIndex — map a key code to a page position.
fn candidate_index_from_code(processor: &std::sync::Arc<Mutex<Processor>>, code: u32) -> Option<usize> {
        let processor = processor.lock().unwrap_or_else(|p| p.into_inner());
        // The modifier guard already ran in test_key (unmodified digits
        // only reach here) — pass 0 for the check inside options_digit.
        crate::candview::options_digit(code, 0, processor.keys.candidate_list_index_range())
}

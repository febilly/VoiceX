use std::time::Instant;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Variant::{VT_BOOL, VT_UNKNOWN, VariantClear};
use windows::Win32::UI::Accessibility::{
    CUIAutomation8, IUIAutomation, IUIAutomation2, IUIAutomationElement,
    IUIAutomationTextEditPattern, IUIAutomationTextPattern, IUIAutomationTextPattern2,
    IUIAutomationTextRange, IUIAutomationValuePattern, TextPatternRangeEndpoint_End,
    TextPatternRangeEndpoint_Start, TextUnit_Character,
    UIA_ComboBoxControlTypeId as UIA_COMBO_BOX_CONTROL_TYPE_ID,
    UIA_DocumentControlTypeId as UIA_DOCUMENT_CONTROL_TYPE_ID,
    UIA_EditControlTypeId as UIA_EDIT_CONTROL_TYPE_ID, UIA_IsReadOnlyAttributeId,
    UIA_TextControlTypeId, UIA_TextEditPatternId, UIA_TextPattern2Id, UIA_TextPatternId,
    UIA_ValuePatternId,
};
use windows::core::{BSTR, Interface};

use super::{OwnedSnapshot, ReadError};

use super::window::{CONTEXT_UNITS, EdgeGuards, MAX_UNITS};

pub(super) struct NativeReader {
    automation: Result<IUIAutomation, i32>,
    initialized: bool,
    target: Option<(u64, u64, IUIAutomationElement)>,
    window: Option<IUIAutomationTextRange>,
    clipped_edges: (bool, bool),
    guards: EdgeGuards,
}

impl NativeReader {
    pub(super) fn clear(&mut self) {
        self.target = None;
        self.window = None;
        self.clipped_edges = (false, false);
        self.guards = EdgeGuards::default();
    }
    pub(super) fn new() -> Self {
        let initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
        let automation = if initialized {
            (|| -> windows::core::Result<IUIAutomation> {
                let automation: IUIAutomation =
                    unsafe { CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER) }?;
                let bounded = automation.cast::<IUIAutomation2>()?;
                unsafe {
                    bounded.SetConnectionTimeout(200)?;
                    bounded.SetTransactionTimeout(200)?;
                }
                Ok(automation)
            })()
            .map_err(|e| e.code().0)
        } else {
            Err(-1)
        };
        Self {
            automation,
            initialized,
            target: None,
            window: None,
            clipped_edges: (false, false),
            guards: EdgeGuards::default(),
        }
    }

    pub(super) fn capture(
        &mut self,
        generation: u64,
        expected_pid: u32,
        lookbehind: usize,
    ) -> Result<OwnedSnapshot, ReadError> {
        self.clear();
        let automation = self
            .automation
            .as_ref()
            .map_err(|e| ReadError::Native(*e))?;
        let raw = unsafe { automation.GetFocusedElement() }.map_err(native)?;
        if unsafe { raw.CurrentProcessId() }.map_err(native)? as u32 != expected_pid {
            return Err(ReadError::TargetChanged);
        }
        let element = resolve_editable_focus(automation, raw, expected_pid)?;
        check_control(automation, &element)?;
        if composition_state(&element) == super::CompositionState::Active {
            return Err(ReadError::CompositionActive);
        }
        if unsafe { element.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) }
            .is_ok()
        {
            let (window, clipped_edges) = local_window(&element, lookbehind)?;
            self.clipped_edges = clipped_edges;
            self.window = Some(window);
        } else {
            self.clipped_edges = (false, false);
            self.window = None;
        }
        self.target = Some((generation, super::target_token(), element));
        self.read(generation)
    }

    pub(super) fn reframe(
        &mut self,
        generation: u64,
        target: u64,
        lookbehind: usize,
    ) -> Result<OwnedSnapshot, ReadError> {
        let automation = self
            .automation
            .as_ref()
            .map_err(|e| ReadError::Native(*e))?;
        let (stored_generation, token, element) =
            self.target.as_ref().ok_or(ReadError::TargetChanged)?;
        if *stored_generation != generation {
            return Err(ReadError::StaleGeneration);
        }
        if *token != target {
            return Err(ReadError::TargetChanged);
        }
        same_focus(automation, element)?;
        check_control(automation, element)?;
        if composition_state(element) == super::CompositionState::Active {
            return Err(ReadError::CompositionActive);
        }
        if unsafe { element.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) }
            .is_ok()
        {
            let (window, clipped_edges) = local_window(element, lookbehind)?;
            self.window = Some(window);
            self.clipped_edges = clipped_edges;
        } else {
            self.window = None;
            self.clipped_edges = (false, false);
        }
        self.guards = EdgeGuards::default();
        self.read(generation)
    }

    pub(super) fn read(&mut self, generation: u64) -> Result<OwnedSnapshot, ReadError> {
        let automation = self
            .automation
            .as_ref()
            .map_err(|e| ReadError::Native(*e))?;
        let (target_generation, token, element) =
            self.target.as_ref().ok_or(ReadError::TargetChanged)?;
        if *target_generation != generation {
            return Err(ReadError::StaleGeneration);
        }
        same_focus(automation, element)?;
        check_control(automation, element)?;
        let composition_before = composition_state(element);
        if composition_before == super::CompositionState::Active {
            return Err(ReadError::CompositionActive);
        }
        if self.window.is_none() {
            let text = read_value_pattern(element)?;
            same_focus(automation, element)?;
            check_control(automation, element)?;
            let composition_after = composition_state(element);
            if composition_after == super::CompositionState::Active {
                return Err(ReadError::CompositionActive);
            }
            let selection_utf16 = super::selection_for_value_only(text.is_empty());
            return Ok(OwnedSnapshot {
                target: *token,
                process_id: unsafe { element.CurrentProcessId() }.map_err(native)? as u32,
                text,
                selection_utf16,
                read_at: Instant::now(),
                event_driven: false,
                composition: if composition_before == composition_after {
                    composition_before
                } else {
                    super::CompositionState::Unknown
                },
                reset_detection: false,
            });
        }
        let pattern =
            unsafe { element.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) }
                .map_err(native)?;
        let document = unsafe { pattern.DocumentRange() }.map_err(native)?;
        // For a complete, previously bounded editor the stable identity is
        // the focused control, not a COM text range. Chromium can replace its
        // text nodes on every edit; a retained range can then refer to detached
        // nodes even when the editor is still focused. Reacquire its document
        // range. For a clipped window, keep the original interior anchors and
        // guards; never silently follow the caret into unrelated text.
        let window = if self.clipped_edges == (false, false) {
            &document
        } else {
            let window = self.window.as_ref().ok_or(ReadError::TargetChanged)?;
            unsafe {
                if !self.clipped_edges.0 {
                    window
                        .MoveEndpointByRange(
                            TextPatternRangeEndpoint_Start,
                            &document,
                            TextPatternRangeEndpoint_Start,
                        )
                        .map_err(native)?;
                }
                if !self.clipped_edges.1 {
                    window
                        .MoveEndpointByRange(
                            TextPatternRangeEndpoint_End,
                            &document,
                            TextPatternRangeEndpoint_End,
                        )
                        .map_err(native)?;
                }
            }
            window
        };
        // Both whole and clipped fields retain the same bounded read limit.
        let text = bounded_text(
            unsafe { window.GetText((MAX_UNITS + 1) as i32) }
                .map_err(native)?
                .to_string(),
        )?;
        if text.is_empty()
            && unsafe {
                document.CompareEndpoints(
                    TextPatternRangeEndpoint_Start,
                    &document,
                    TextPatternRangeEndpoint_End,
                )
            }
            .map_err(native)?
                != 0
        {
            return Err(ReadError::WindowChanged);
        }
        let selected = selected_range(element, &pattern)?;
        let before_start = unsafe {
            selected.CompareEndpoints(
                TextPatternRangeEndpoint_Start,
                window,
                TextPatternRangeEndpoint_Start,
            )
        }
        .map_err(native)?
            < 0;
        let after_end = unsafe {
            selected.CompareEndpoints(
                TextPatternRangeEndpoint_End,
                window,
                TextPatternRangeEndpoint_End,
            )
        }
        .map_err(native)?
            > 0;
        let (start_text, end_text) = if before_start || after_end {
            if self.clipped_edges != (false, false) {
                return Err(ReadError::WindowChanged);
            }
            let prefix = verified_boundary_caret(
                automation,
                element,
                window,
                &selected,
                &text,
                before_start,
                after_end,
            )?;
            (prefix.clone(), prefix)
        } else {
            (
                selection_prefix(window, &selected, TextPatternRangeEndpoint_Start, &text)?,
                selection_prefix(window, &selected, TextPatternRangeEndpoint_End, &text)?,
            )
        };
        if !text.starts_with(&start_text)
            || !text.starts_with(&end_text)
            || !end_text.starts_with(&start_text)
        {
            // A provider can change the document between two range reads.
            // Leave this sample unresolved; the next read still checks focus
            // and editability and uses the same control identity.
            return Err(ReadError::WindowChanged);
        }
        if self.clipped_edges == (false, false)
            && unsafe { window.GetText((MAX_UNITS + 1) as i32) }
                .map_err(native)?
                .to_string()
                != text
        {
            return Err(ReadError::WindowChanged);
        }
        self.guards
            .check(&text, self.clipped_edges.0, self.clipped_edges.1)?;
        same_focus(automation, element)?;
        check_control(automation, element)?;
        let composition_after = composition_state(element);
        if composition_after == super::CompositionState::Active {
            return Err(ReadError::CompositionActive);
        }
        let selection_utf16 = start_text.encode_utf16().count()..end_text.encode_utf16().count();
        // Resets are only recognised in a whole, bounded field whose provider
        // reports per-range editability; otherwise the observation keeps its
        // wholesale-replacement guard.
        let reset_detection = self.clipped_edges == (false, false)
            && read_only_attribute(automation, window)? != ReadOnly::Unsupported;
        if reset_detection
            && super::empty_caret_prefix(&text, &selection_utf16)
            && !text.chars().all(super::super::range::is_blank)
        {
            // A mixed/unsupported attribute does not establish a reset. Require
            // a caret before an explicitly read-only text range, not after an
            // atomic mention or alongside ordinary editable text.
            // Exclude generated surrounding line breaks, whose editability can
            // differ from the hint. Search only the bounded, whole-field window.
            let needle = BSTR::from(text.trim_matches(super::super::range::is_blank));
            let mut raw = std::ptr::null_mut();
            // S_OK + null means that a concurrent edit removed the text. The
            // generated wrapper cannot represent that successful no-match.
            unsafe {
                (window.vtable().FindText)(
                    window.as_raw(),
                    std::mem::transmute_copy(&needle),
                    false.into(),
                    false.into(),
                    &mut raw,
                )
            }
            .ok()
            .map_err(native)?;
            if raw.is_null() {
                return Err(ReadError::WindowChanged);
            }
            let display = unsafe { IUIAutomationTextRange::from_raw(raw) };
            if read_only_attribute(automation, &display)? == ReadOnly::Yes {
                return Err(ReadError::FieldCleared);
            }
        }
        Ok(OwnedSnapshot {
            target: *token,
            process_id: unsafe { element.CurrentProcessId() }.map_err(native)? as u32,
            text,
            selection_utf16: Some(selection_utf16),
            read_at: Instant::now(),
            event_driven: false,
            composition: if composition_before == composition_after {
                composition_before
            } else {
                super::CompositionState::Unknown
            },
            reset_detection,
        })
    }
}

impl Drop for NativeReader {
    fn drop(&mut self) {
        self.target = None;
        // Release the COM client on this worker before leaving its apartment.
        self.automation = Err(-1);
        if self.initialized {
            unsafe { CoUninitialize() };
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadOnly {
    Yes,
    No,
    Mixed,
    Unsupported,
}

fn read_only_attribute(
    automation: &IUIAutomation,
    range: &IUIAutomationTextRange,
) -> Result<ReadOnly, ReadError> {
    let mut value =
        unsafe { range.GetAttributeValue(UIA_IsReadOnlyAttributeId) }.map_err(native)?;
    let inner = unsafe { &value.Anonymous.Anonymous };
    let attribute = if inner.vt == VT_BOOL {
        if unsafe { inner.Anonymous.boolVal }.as_bool() {
            ReadOnly::Yes
        } else {
            ReadOnly::No
        }
    } else if inner.vt == VT_UNKNOWN {
        // Mixed and not-supported are both COM sentinels, told apart by identity.
        let mixed = unsafe { automation.ReservedMixedAttributeValue() }.map_err(native)?;
        let sentinel = unsafe { &inner.Anonymous.punkVal };
        if sentinel
            .as_ref()
            .is_some_and(|value| value.as_raw() == mixed.as_raw())
        {
            ReadOnly::Mixed
        } else {
            ReadOnly::Unsupported
        }
    } else {
        ReadOnly::Unsupported
    };
    unsafe { VariantClear(&mut value) }.map_err(native)?;
    Ok(attribute)
}

/// Use an actively focused caret only if UIA reports no selected ranges.
fn selected_range(
    element: &IUIAutomationElement,
    pattern: &IUIAutomationTextPattern,
) -> Result<IUIAutomationTextRange, ReadError> {
    let selections = unsafe { pattern.GetSelection() }.map_err(native)?;
    match unsafe { selections.Length() }.map_err(native)? {
        1 => unsafe { selections.GetElement(0) }.map_err(native),
        0 => {
            let pattern = unsafe {
                element.GetCurrentPatternAs::<IUIAutomationTextPattern2>(UIA_TextPattern2Id)
            }
            .map_err(|_| ReadError::SelectionUnavailable)?;
            let mut active = Default::default();
            let caret = unsafe { pattern.GetCaretRange(&mut active) }.map_err(native)?;
            if !active.as_bool() {
                return Err(ReadError::SelectionUnavailable);
            }
            let length = unsafe {
                caret.CompareEndpoints(
                    TextPatternRangeEndpoint_Start,
                    &caret,
                    TextPatternRangeEndpoint_End,
                )
            }
            .map_err(native)?;
            if length != 0 {
                return Err(ReadError::SelectionUnavailable);
            }
            Ok(caret)
        }
        _ => Err(ReadError::MultipleSelections),
    }
}

/// Endpoint equality is stronger evidence than the text a provider happens
/// to return for an empty prefix. Read an interior prefix only when needed.
fn selection_prefix(
    window: &IUIAutomationTextRange,
    selected: &IUIAutomationTextRange,
    endpoint: windows::Win32::UI::Accessibility::TextPatternRangeEndpoint,
    text: &str,
) -> Result<String, ReadError> {
    if unsafe { selected.CompareEndpoints(endpoint, window, TextPatternRangeEndpoint_Start) }
        .map_err(native)?
        == 0
    {
        return Ok(String::new());
    }
    if unsafe { selected.CompareEndpoints(endpoint, window, TextPatternRangeEndpoint_End) }
        .map_err(native)?
        == 0
    {
        return Ok(text.to_owned());
    }
    let prefix = unsafe { window.Clone() }.map_err(native)?;
    unsafe { prefix.MoveEndpointByRange(TextPatternRangeEndpoint_End, selected, endpoint) }
        .map_err(native)?;
    bounded_text(
        unsafe { prefix.GetText((MAX_UNITS + 1) as i32) }
            .map_err(native)?
            .to_string(),
    )
}

/// A renderer may represent the last caret as an accessibility-tree position
/// just beyond the editor's DocumentRange, even though the caret is in the
/// editor. Only accept the anomaly for a collapsed selection whose enclosing
/// element belongs to this editor and whose value/text partition agrees.
fn range_in_editor(
    automation: &IUIAutomation,
    element: &IUIAutomationElement,
    range: &IUIAutomationTextRange,
) -> Result<bool, ReadError> {
    let mut current = unsafe { range.GetEnclosingElement() }.map_err(native)?;
    let pid = unsafe { element.CurrentProcessId() }.map_err(native)?;
    let walker = unsafe { automation.RawViewWalker() }.map_err(native)?;
    for _ in 0..8 {
        if unsafe { current.CurrentProcessId() }.map_err(native)? != pid {
            return Ok(false);
        }
        check_not_password(&current)?;
        if unsafe { automation.CompareElements(&current, element) }
            .map_err(native)?
            .as_bool()
        {
            return Ok(true);
        }
        let Ok(parent) = (unsafe { walker.GetParentElement(&current) }) else {
            return Ok(false);
        };
        current = parent;
    }
    Ok(false)
}

fn boundary_prefix<'a>(
    text: &'a str,
    value: &str,
    prefix: &str,
    suffix: &str,
    before_start: bool,
    after_end: bool,
) -> Option<&'a str> {
    if value != text {
        return None;
    }
    match (before_start, after_end) {
        (true, false) if prefix.is_empty() && suffix == text => Some(""),
        (false, true) if prefix == text && suffix.is_empty() => Some(text),
        _ => None,
    }
}

fn verified_boundary_caret(
    automation: &IUIAutomation,
    element: &IUIAutomationElement,
    window: &IUIAutomationTextRange,
    selected: &IUIAutomationTextRange,
    text: &str,
    before_start: bool,
    after_end: bool,
) -> Result<String, ReadError> {
    if before_start == after_end
        || unsafe {
            selected.CompareEndpoints(
                TextPatternRangeEndpoint_Start,
                selected,
                TextPatternRangeEndpoint_End,
            )
        }
        .map_err(native)?
            != 0
        || !range_in_editor(automation, element, selected)?
    {
        return Err(ReadError::WindowChanged);
    }
    let value = read_value_pattern(element)?;
    if value != text {
        return Err(ReadError::WindowChanged);
    }
    let prefix = unsafe { window.Clone() }.map_err(native)?;
    let suffix = unsafe { window.Clone() }.map_err(native)?;
    unsafe {
        prefix
            .MoveEndpointByRange(
                TextPatternRangeEndpoint_End,
                selected,
                TextPatternRangeEndpoint_Start,
            )
            .map_err(native)?;
        suffix
            .MoveEndpointByRange(
                TextPatternRangeEndpoint_Start,
                selected,
                TextPatternRangeEndpoint_End,
            )
            .map_err(native)?;
    }
    let prefix = bounded_text(
        unsafe { prefix.GetText((MAX_UNITS + 1) as i32) }
            .map_err(native)?
            .to_string(),
    )?;
    let suffix = bounded_text(
        unsafe { suffix.GetText((MAX_UNITS + 1) as i32) }
            .map_err(native)?
            .to_string(),
    )?;
    boundary_prefix(text, &value, &prefix, &suffix, before_start, after_end)
        .map(str::to_owned)
        .ok_or(ReadError::WindowChanged)
}

fn local_window(
    element: &IUIAutomationElement,
    lookbehind: usize,
) -> Result<(IUIAutomationTextRange, (bool, bool)), ReadError> {
    let pattern =
        unsafe { element.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) }
            .map_err(native)?;
    let document = unsafe { pattern.DocumentRange() }.map_err(native)?;
    // Chromium's character-unit movement can cross an input's accessibility
    // subtree into unrelated page controls. A field fitting either context
    // limit can be read directly without moving the selection at all.
    let whole_limit = lookbehind.min(CONTEXT_UNITS);
    let whole_text = unsafe { document.GetText((whole_limit + 1) as i32) }
        .map_err(native)?
        .to_string();
    if whole_text.encode_utf16().count() <= whole_limit {
        return Ok((document, (false, false)));
    }
    let selected = selected_range(element, &pattern)?;
    let window = unsafe { selected.Clone() }.map_err(native)?;
    let lookbehind = i32::try_from(lookbehind).map_err(|_| ReadError::TooLarge)?;
    unsafe {
        window
            .MoveEndpointByUnit(
                TextPatternRangeEndpoint_Start,
                TextUnit_Character,
                -lookbehind,
            )
            .map_err(native)?;
        window
            .MoveEndpointByUnit(
                TextPatternRangeEndpoint_End,
                TextUnit_Character,
                CONTEXT_UNITS as i32,
            )
            .map_err(native)?;
    }
    // Larger editors still retain bounded interior anchors. Clamp movements
    // that crossed either document edge before reading any window text.
    for (endpoint, outside_sign) in [
        (TextPatternRangeEndpoint_Start, -1),
        (TextPatternRangeEndpoint_End, 1),
    ] {
        let comparison =
            unsafe { window.CompareEndpoints(endpoint, &document, endpoint) }.map_err(native)?;
        if comparison.signum() == outside_sign {
            unsafe { window.MoveEndpointByRange(endpoint, &document, endpoint) }
                .map_err(native)?;
        }
    }
    let clipped_edges = (
        unsafe {
            window.CompareEndpoints(
                TextPatternRangeEndpoint_Start,
                &document,
                TextPatternRangeEndpoint_Start,
            )
        }
        .map_err(native)?
            > 0,
        unsafe {
            window.CompareEndpoints(
                TextPatternRangeEndpoint_End,
                &document,
                TextPatternRangeEndpoint_End,
            )
        }
        .map_err(native)?
            < 0,
    );
    Ok((window, clipped_edges))
}

fn composition_state(element: &IUIAutomationElement) -> super::CompositionState {
    let Ok(pattern) = (unsafe {
        element.GetCurrentPatternAs::<IUIAutomationTextEditPattern>(UIA_TextEditPatternId)
    }) else {
        return super::CompositionState::Unknown;
    };
    // The native contract permits S_OK + null. The generated interface return
    // type cannot represent that successful no-composition result.
    let mut raw = std::ptr::null_mut();
    let result = unsafe { (pattern.vtable().GetActiveComposition)(pattern.as_raw(), &mut raw) };
    let active = !raw.is_null();
    if active {
        drop(unsafe { windows::core::IUnknown::from_raw(raw) });
    }
    if result.is_err() {
        super::CompositionState::Unknown
    } else if active {
        super::CompositionState::Active
    } else {
        super::CompositionState::Inactive
    }
}

fn native(error: windows::core::Error) -> ReadError {
    ReadError::Native(error.code().0)
}

fn same_focus(automation: &IUIAutomation, element: &IUIAutomationElement) -> Result<(), ReadError> {
    let focused = unsafe { automation.GetFocusedElement() }.map_err(native)?;
    if unsafe { automation.CompareElements(element, &focused) }
        .map_err(native)?
        .as_bool()
    {
        return Ok(());
    }
    let expected_pid = unsafe { element.CurrentProcessId() }.map_err(native)? as u32;
    if unsafe { focused.CurrentProcessId() }.map_err(native)? as u32 != expected_pid {
        return Err(ReadError::TargetChanged);
    }
    let resolved = match resolve_editable_focus(automation, focused, expected_pid) {
        Err(
            ReadError::ControlTypeUnsupported
            | ReadError::ControlNotFocusable
            | ReadError::ControlReadOnly
            | ReadError::EditablePatternMissing
            | ReadError::ComboTextPatternMissing
            | ReadError::DocumentEditabilityUnknown,
        ) => return Err(ReadError::TargetChanged),
        result => result?,
    };
    if !unsafe { automation.CompareElements(element, &resolved) }
        .map_err(native)?
        .as_bool()
    {
        return Err(ReadError::TargetChanged);
    }
    Ok(())
}

fn check_not_password(element: &IUIAutomationElement) -> Result<(), ReadError> {
    // Any failure to establish the password property denies access to text.
    if unsafe { element.CurrentIsPassword() }
        .map_err(|_| ReadError::SecurityUnknown)?
        .as_bool()
    {
        return Err(ReadError::SecureInput);
    }
    Ok(())
}

fn resolve_editable_focus(
    automation: &IUIAutomation,
    element: IUIAutomationElement,
    expected_pid: u32,
) -> Result<IUIAutomationElement, ReadError> {
    check_not_password(&element)?;
    let error = match check_control(automation, &element) {
        Ok(()) => return Ok(element),
        Err(error) => error,
    };
    // Only climb from inline text leaves inside rich editors, never from
    // buttons, links, list items, or arbitrary page controls.
    if unsafe { element.CurrentControlType() }.map_err(native)? != UIA_TextControlTypeId {
        return Err(error);
    }
    let walker = unsafe { automation.ControlViewWalker() }.map_err(native)?;
    let mut current = element.clone();
    for _ in 0..4 {
        let Ok(parent) = (unsafe { walker.GetParentElement(&current) }) else {
            break;
        };
        if unsafe { parent.CurrentProcessId() }.map_err(native)? as u32 != expected_pid {
            break;
        }
        check_not_password(&parent)?;
        match check_control(automation, &parent) {
            Ok(()) => return Ok(parent),
            Err(ReadError::ControlTypeUnsupported) => current = parent,
            Err(error) => return Err(error),
        }
    }
    Err(error)
}

fn value_pattern_writable(element: &IUIAutomationElement) -> Result<Option<bool>, ReadError> {
    let Ok(pattern) =
        (unsafe { element.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) })
    else {
        return Ok(None);
    };
    let read_only = unsafe { pattern.CurrentIsReadOnly() }
        .map_err(native)?
        .as_bool();
    Ok(Some(!read_only))
}

fn read_value_pattern(element: &IUIAutomationElement) -> Result<String, ReadError> {
    let pattern =
        unsafe { element.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) }
            .map_err(|_| ReadError::EditablePatternMissing)?;
    if unsafe { pattern.CurrentIsReadOnly() }
        .map_err(native)?
        .as_bool()
    {
        return Err(ReadError::ControlReadOnly);
    }
    let value = unsafe { pattern.CurrentValue() }
        .map_err(native)?
        .to_string();
    bounded_text(value)
}

fn check_editable(
    automation: &IUIAutomation,
    element: &IUIAutomationElement,
    control_type: windows::Win32::UI::Accessibility::UIA_CONTROLTYPE_ID,
) -> Result<(), ReadError> {
    let value_writable = value_pattern_writable(element)?;
    if value_writable == Some(false) {
        return Err(ReadError::ControlReadOnly);
    }
    let pattern =
        unsafe { element.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) }.ok();
    let text_read_only = pattern
        .as_ref()
        .map(|pattern| {
            let document = unsafe { pattern.DocumentRange() }.map_err(native)?;
            read_only_attribute(automation, &document)
        })
        .transpose()?;
    let result = editable_evidence(control_type, value_writable, text_read_only, None);
    if result != Err(ReadError::DocumentEditabilityUnknown) {
        return result;
    }
    // Some rich editors expose mixed editability for the whole document.
    // Accept only explicit writable evidence at the focused selection/caret.
    let Some(pattern) = pattern.as_ref() else {
        return result;
    };
    let selected = selected_range(element, pattern)?;
    let selection = read_only_attribute(automation, &selected)?;
    editable_evidence(
        control_type,
        value_writable,
        text_read_only,
        Some(selection),
    )
}

fn editable_evidence(
    control_type: windows::Win32::UI::Accessibility::UIA_CONTROLTYPE_ID,
    value_writable: Option<bool>,
    document: Option<ReadOnly>,
    selection: Option<ReadOnly>,
) -> Result<(), ReadError> {
    if value_writable == Some(false) || document == Some(ReadOnly::Yes) {
        return Err(ReadError::ControlReadOnly);
    }
    match control_type {
        // Non-text dropdowns only expose ValuePattern.
        UIA_COMBO_BOX_CONTROL_TYPE_ID if document.is_none() => {
            Err(ReadError::ComboTextPatternMissing)
        }
        // Web page roots may appear focusable. Require positive editability.
        UIA_DOCUMENT_CONTROL_TYPE_ID
            if document != Some(ReadOnly::No)
                && value_writable != Some(true)
                && selection != Some(ReadOnly::No) =>
        {
            Err(ReadError::DocumentEditabilityUnknown)
        }
        _ if document.is_none() && value_writable != Some(true) => {
            Err(ReadError::EditablePatternMissing)
        }
        _ => Ok(()),
    }
}

fn check_control(
    automation: &IUIAutomation,
    element: &IUIAutomationElement,
) -> Result<(), ReadError> {
    check_not_password(element)?;
    let control_type = unsafe { element.CurrentControlType() }.map_err(native)?;
    if !matches!(
        control_type,
        UIA_EDIT_CONTROL_TYPE_ID | UIA_DOCUMENT_CONTROL_TYPE_ID | UIA_COMBO_BOX_CONTROL_TYPE_ID
    ) {
        return Err(ReadError::ControlTypeUnsupported);
    }
    if !unsafe { element.CurrentIsKeyboardFocusable() }
        .map_err(native)?
        .as_bool()
        && !unsafe { element.CurrentHasKeyboardFocus() }
            .map_err(native)?
            .as_bool()
    {
        return Err(ReadError::ControlNotFocusable);
    }
    check_editable(automation, element, control_type)
}

fn bounded_text(text: String) -> Result<String, ReadError> {
    if text.encode_utf16().count() > MAX_UNITS {
        Err(ReadError::TooLarge)
    } else {
        Ok(text)
    }
}

#[cfg(test)]
mod browser_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anomalous_boundary_requires_exact_value_and_partition() {
        assert_eq!(
            boundary_prefix("前文", "前文", "前文", "", false, true),
            Some("前文")
        );
        assert_eq!(
            boundary_prefix("前文", "前文", "", "前文", true, false),
            Some("")
        );
        for (value, prefix, suffix, before, after) in [
            ("其他", "前文", "", false, true),
            ("前文", "网页前文", "", false, true),
            ("前文", "前", "文", false, true),
            ("前文", "前文", "", true, true),
            ("前文", "", "网页前文", true, false),
        ] {
            assert_eq!(
                boundary_prefix("前文", value, prefix, suffix, before, after),
                None
            );
        }
    }

    #[test]
    fn mixed_document_requires_a_writable_selection() {
        let document = UIA_DOCUMENT_CONTROL_TYPE_ID;
        for selection in [
            None,
            Some(ReadOnly::Yes),
            Some(ReadOnly::Mixed),
            Some(ReadOnly::Unsupported),
        ] {
            assert_eq!(
                editable_evidence(document, None, Some(ReadOnly::Mixed), selection),
                Err(ReadError::DocumentEditabilityUnknown)
            );
        }
        assert_eq!(
            editable_evidence(document, None, Some(ReadOnly::Mixed), Some(ReadOnly::No)),
            Ok(())
        );
        assert_eq!(
            editable_evidence(
                document,
                Some(false),
                Some(ReadOnly::Mixed),
                Some(ReadOnly::No)
            ),
            Err(ReadError::ControlReadOnly)
        );
        assert_eq!(
            editable_evidence(document, None, Some(ReadOnly::Yes), Some(ReadOnly::No)),
            Err(ReadError::ControlReadOnly)
        );
        assert_eq!(
            editable_evidence(UIA_COMBO_BOX_CONTROL_TYPE_ID, Some(true), None, None),
            Err(ReadError::ComboTextPatternMissing)
        );
        assert_eq!(
            editable_evidence(UIA_EDIT_CONTROL_TYPE_ID, None, None, None),
            Err(ReadError::EditablePatternMissing)
        );
    }
}

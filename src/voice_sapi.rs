//! Opt-in native offline speech commands. Never records, stores or sends speech.
use crate::{config::VoiceOptions, ui_model::VoiceStatus};
use anyhow::{bail, ensure, Context, Result};
use std::{
    ffi::c_void,
    mem::ManuallyDrop,
    ptr,
    sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError},
    time::{Duration, Instant},
};
use windows::{
    core::{w, IUnknown, Interface, GUID, PCWSTR, PWSTR},
    Win32::{
        Media::{
            Audio::{
                eCapture, eConsole, Handset, Headset, IMMDevice, IMMDeviceEnumerator, IMMEndpoint,
                MMDeviceEnumerator, Microphone, PKEY_AudioEndpoint_FormFactor, DEVICE_STATE_ACTIVE,
            },
            Speech::*,
        },
        System::Com::{
            CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
            StructuredStorage::{PropVariantClear, PropVariantToUInt32},
            CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, STGM_READ,
        },
    },
};

const DEBOUNCE: Duration = Duration::from_secs(3);
const TEST_DURATION: Duration = Duration::from_secs(10);
const DEVICE_CHECK: Duration = Duration::from_secs(2);
const MAX_EVENTS_PER_WAKE: usize = 96;
const MAX_TOKENS: u32 = 128;
const MAX_WORDS: usize = 32;
const MAX_RETRY: Duration = Duration::from_secs(15);
const GRAMMAR_ID: u64 = 0x5255_5354_5943_4c50;
const FIRST_RULE: u32 = 100;
const REJECT_RULE: u32 = 0x7fff;

#[derive(Debug)]
pub enum VoiceCommand {
    Configure(VoiceOptions),
    ScanDevices,
    Test,
    Shutdown,
}

#[derive(Debug)]
pub enum VoiceEvent {
    State(VoiceStatus, String),
    Level(Option<u8>),
    Devices(Vec<(String, String)>),
    // Reject queued recognitions from prior configurations in the supervisor.
    Clip(VoiceOptions),
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// Only literal words are added. Punctuation acts as separation; internal apostrophes survive.
fn normalize_phrase(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut result = String::new();
    for (i, &ch) in chars.iter().enumerate() {
        if ch.is_alphanumeric() {
            result.extend(ch.to_lowercase());
        } else if matches!(ch, '\'' | '\u{2019}')
            && i > 0
            && i + 1 < chars.len()
            && chars[i - 1].is_alphanumeric()
            && chars[i + 1].is_alphanumeric()
        {
            result.push('\'');
        } else if !result.is_empty() && !result.ends_with(' ') {
            result.push(' ');
        }
    }
    result.trim_end().to_owned()
}

fn command_phrases(custom: &str) -> Result<Vec<String>> {
    ensure!(
        custom.chars().count() <= 120 && !custom.chars().any(char::is_control),
        "The voice phrase is invalid."
    );
    let custom = normalize_phrase(custom);
    ensure!(
        custom.chars().filter(|ch| ch.is_alphanumeric()).count() >= 3
            && custom.split_whitespace().count() <= MAX_WORDS,
        "Choose a spoken command with a few literal words."
    );
    let mut phrases: Vec<String> = [
        "hey rusty clip that",
        "rusty clip that",
        "hey rustyclip clip that",
        "hey rusty clip clip that",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    if !phrases.contains(&custom) {
        phrases.push(custom);
    }
    Ok(phrases)
}

/// Standard categorical SAPI confidence, not uncalibrated engine-specific float.
fn accepts_confidence(sensitivity: u8, rule: i8, words: &[i8]) -> bool {
    if !(0..=1).contains(&rule)
        || words.is_empty()
        || words.len() > MAX_WORDS
        || words.iter().any(|c| !(-1..=1).contains(c))
    {
        return false;
    }
    let low = words.iter().filter(|&&c| c < 0).count();
    match sensitivity {
        0..=34 => rule == 1 && low == 0,
        35..=79 => low == 0,
        _ => low == 0 || (rule == 1 && words.len() >= 3 && low == 1),
    }
}

/// The only supported Microsoft desktop engine exposes normalized floating
/// acoustic confidence (observed on generated fixtures). Require confidence
/// for every word as well as the entire rule: a plausible phrase average alone
/// can hide a misrecognized word. Unsupported/NaN confidence fails closed.
/// A higher sensitivity cannot disable the safety floor.
fn accepts_engine_confidence(sensitivity: u8, rule: f32, words: &[f32]) -> bool {
    if !rule.is_finite()
        || !(0.0..=1.0).contains(&rule)
        || words.is_empty()
        || words.len() > MAX_WORDS
        || words
            .iter()
            .any(|&v| !v.is_finite() || !(0.0..=1.0).contains(&v))
    {
        return false;
    }
    let sensitivity = f32::from(sensitivity.min(100)) / 100.0;
    let word_floor = 0.945 - 0.025 * sensitivity;
    let rule_floor = 0.95 - 0.01 * sensitivity;
    rule >= rule_floor && words.iter().all(|&v| v >= word_floor)
}

struct Apartment;
impl Apartment {
    fn enter() -> Result<Self> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
        Ok(Self)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}
struct ComMemory(*mut c_void);
impl Drop for ComMemory {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CoTaskMemFree(Some(self.0.cast_const())) };
        }
    }
}
fn owned_string(text: PWSTR) -> Result<String> {
    ensure!(!text.0.is_null(), "Speech token returned no text.");
    let _memory = ComMemory(text.0.cast());
    let result = unsafe { text.to_string()? };
    ensure!(
        result.len() <= 1024,
        "Speech token text exceeds its size limit."
    );
    Ok(result)
}
fn category_tokens(id: PCWSTR) -> Result<Vec<ISpObjectToken>> {
    let category: ISpObjectTokenCategory =
        unsafe { CoCreateInstance(&SpObjectTokenCategory, None, CLSCTX_INPROC_SERVER)? };
    // Read existing Windows tokens only; never modify registry settings.
    unsafe { category.SetId(id, false)? };
    let tokens = unsafe { category.EnumTokens(PCWSTR::null(), PCWSTR::null())? };
    let mut count = 0;
    unsafe { tokens.GetCount(&mut count)? };
    Ok((0..count.min(MAX_TOKENS))
        .filter_map(|i| unsafe { tokens.Item(i).ok() })
        .collect())
}

/// Only the installed Microsoft desktop English local recognizer, never a shared
/// or unknown engine. Do not select third-party or online speech services.
fn offline_engine() -> Result<(ISpObjectToken, u16)> {
    let tokens = category_tokens(SPCAT_RECOGNIZERS)?;
    for (suffix, language) in [("MS-1033-80-DESK", 0x0409), ("MS-2057-80-DESK", 0x0809)] {
        let expected = format!(
            "HKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Speech\\Recognizers\\Tokens\\{suffix}"
        );
        for token in &tokens {
            let Ok(id) = (unsafe { token.GetId() })
                .map_err(anyhow::Error::from)
                .and_then(owned_string)
            else {
                continue;
            };
            if !id.eq_ignore_ascii_case(&expected) {
                continue;
            }
            let clsid = owned_string(unsafe { token.GetStringValue(w!("CLSID"))? })?;
            ensure!(
                clsid.eq_ignore_ascii_case("{DAC9F469-0C67-4643-9258-87EC128C5941}"),
                "No supported offline Microsoft English speech engine."
            );
            return Ok((token.clone(), language));
        }
    }
    bail!("Install the Windows English desktop speech recognition component.")
}

fn endpoint_id(device: &IMMDevice) -> Result<String> {
    owned_string(unsafe { device.GetId()? })
}
fn microphone_label(label: &str) -> bool {
    let lower = label.to_lowercase();
    ![
        "stereo mix",
        "wave out mix",
        "waveout mix",
        "what u hear",
        "what you hear",
        "loopback",
        "monitor of",
        "cable output",
        "virtual audio cable",
    ]
    .iter()
    .any(|blocked| lower.contains(blocked))
}
fn is_microphone(device: &IMMDevice) -> Result<bool> {
    if unsafe { device.GetState()? } != DEVICE_STATE_ACTIVE {
        return Ok(false);
    }
    let endpoint: IMMEndpoint = device.cast()?;
    if unsafe { endpoint.GetDataFlow()? } != eCapture {
        return Ok(false);
    }
    let store = unsafe { device.OpenPropertyStore(STGM_READ)? };
    let mut value = unsafe { store.GetValue(&PKEY_AudioEndpoint_FormFactor)? };
    let factor = unsafe { PropVariantToUInt32(&value) };
    let _ = unsafe { PropVariantClear(&mut value) };
    Ok([Microphone.0 as u32, Headset.0 as u32, Handset.0 as u32].contains(&factor?))
}
struct MicToken {
    id: String,
    endpoint: String,
    label: String,
    token: ISpObjectToken,
}
fn mic_tokens(enumerator: &IMMDeviceEnumerator) -> Result<Vec<MicToken>> {
    const PREFIX: &str =
        "HKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Speech\\AudioInput\\TokenEnums\\MMAudioIn\\";
    let mut result = Vec::new();
    for token in category_tokens(SPCAT_AUDIOIN)? {
        let Ok(id) = (unsafe { token.GetId() })
            .map_err(anyhow::Error::from)
            .and_then(owned_string)
        else {
            continue;
        };
        // Require an actual active capture endpoint, not an arbitrary token,
        // render loopback or the anonymous SAPI generic default token.
        let Some(prefix) = id.get(..PREFIX.len()) else {
            continue;
        };
        if !prefix.eq_ignore_ascii_case(PREFIX) {
            continue;
        }
        let endpoint = &id[PREFIX.len()..];
        if endpoint.is_empty() {
            continue;
        }
        let endpoint_wide = wide(endpoint);
        let Ok(device) = (unsafe { enumerator.GetDevice(PCWSTR(endpoint_wide.as_ptr())) }) else {
            continue;
        };
        if !is_microphone(&device).unwrap_or(false)
            || !endpoint_id(&device).is_ok_and(|actual| actual.eq_ignore_ascii_case(endpoint))
        {
            continue;
        }
        let Ok(label) = (unsafe { token.GetStringValue(PCWSTR::null()) })
            .map_err(anyhow::Error::from)
            .and_then(owned_string)
        else {
            continue;
        };
        if label.trim().is_empty() || !microphone_label(&label) {
            continue;
        }
        result.push(MicToken {
            endpoint: endpoint.to_owned(),
            id,
            label,
            token,
        });
    }
    result.sort_by(|a, b| {
        a.label
            .to_lowercase()
            .cmp(&b.label.to_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok(result)
}
fn create_enumerator() -> Result<IMMDeviceEnumerator> {
    Ok(unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_INPROC_SERVER)? })
}
fn default_endpoint(enumerator: &IMMDeviceEnumerator) -> Result<String> {
    let device = unsafe { enumerator.GetDefaultAudioEndpoint(eCapture, eConsole)? };
    ensure!(
        is_microphone(&device)?,
        "Default input is not a microphone."
    );
    endpoint_id(&device)
}
fn select_mic(enumerator: &IMMDeviceEnumerator, options: &VoiceOptions) -> Result<MicToken> {
    let tokens = mic_tokens(enumerator)?;
    if let Some(selected) = options.microphone.as_deref() {
        return tokens
            .into_iter()
            .find(|t| t.id.eq_ignore_ascii_case(selected))
            .context("Selected voice microphone is unavailable.");
    }
    let default = default_endpoint(enumerator)?;
    tokens
        .into_iter()
        .find(|t| t.endpoint.eq_ignore_ascii_case(&default))
        .context("Default voice microphone is unavailable.")
}
/// Enumerates tokens without activating a microphone, recognizer, or stream.
fn scan_devices() -> Result<Vec<(String, String)>> {
    let _com = Apartment::enter()?;
    let enumerator = create_enumerator()?;
    Ok(mic_tokens(&enumerator)?
        .into_iter()
        .map(|m| (m.id, m.label))
        .collect())
}

// Same ownership rules as Windows SDK SpClearEvent; release every event payload.
struct SpeechEvent(SPEVENT);
impl SpeechEvent {
    fn kind(&self) -> u16 {
        self.0._bitfield as u16
    }
    fn param_type(&self) -> i32 {
        ((self.0._bitfield as u32 >> 16) & 0xffff) as i32
    }
}
impl Drop for SpeechEvent {
    fn drop(&mut self) {
        let raw = self.0.lParam.0 as *mut c_void;
        if raw.is_null() {
            return;
        }
        unsafe {
            match self.param_type() {
                x if x == SPET_LPARAM_IS_OBJECT.0 || x == SPET_LPARAM_IS_TOKEN.0 => {
                    drop(IUnknown::from_raw(raw))
                }
                x if x == SPET_LPARAM_IS_POINTER.0 || x == SPET_LPARAM_IS_STRING.0 => {
                    CoTaskMemFree(Some(raw.cast_const()))
                }
                _ => {}
            }
        }
    }
}
fn speech_interest() -> u64 {
    // SPFEI_FLAGCHECK (Windows SDK sapi.h) required in both masks.
    (1u64 << SPEI_RESERVED1.0)
        | (1u64 << SPEI_RESERVED2.0)
        | (1u64 << SPEI_RECOGNITION.0)
        | (1u64 << SPEI_SR_AUDIO_LEVEL.0)
        | (1u64 << SPEI_END_SR_STREAM.0)
}
struct NativeRecognition {
    grammar: ISpRecoGrammar,
    context: ISpRecoContext,
    recognizer: ISpRecognizer,
    rule_count: usize,
    #[cfg(test)]
    fixture_diagnostics: bool,
    #[cfg(test)]
    fixture_disable_engine_floor: bool,
}
impl NativeRecognition {
    /// Production and synthetic WAV fixture use this exact grammar and event gate.
    fn start(input: &IUnknown, options: &VoiceOptions) -> Result<Self> {
        Self::start_with_rejection(input, options, true, 0.2)
    }

    fn start_with_rejection(
        input: &IUnknown,
        options: &VoiceOptions,
        rejection: bool,
        command_weight: f32,
    ) -> Result<Self> {
        let phrases = command_phrases(&options.phrase)?;
        let (token, language) = offline_engine()?;
        let recognizer: ISpRecognizer =
            unsafe { CoCreateInstance(&SpInprocRecognizer, None, CLSCTX_INPROC_SERVER)? };
        unsafe {
            recognizer.SetRecognizer(&token)?;
            recognizer.SetRecoState(SPRST_INACTIVE_WITH_PURGE)?;
            // Instance-only setting; never change PersistedBackgroundAdaptation.
            recognizer.SetPropertyNum(SPPROP_ADAPTATION_ON, 0)?;
            recognizer.SetInput(input, true)?;
        }
        let context = unsafe { recognizer.CreateRecoContext()? };
        let grammar = unsafe { context.CreateGrammar(GRAMMAR_ID)? };
        let native = Self {
            grammar,
            context,
            recognizer,
            rule_count: phrases.len(),
            #[cfg(test)]
            fixture_diagnostics: false,
            #[cfg(test)]
            fixture_disable_engine_floor: false,
        };
        // A partly initialized recognition object is still stopped by Drop.
        unsafe {
            native
                .context
                .SetAudioOptions(SPAO_NONE, &GUID::zeroed(), ptr::null())?;
            native.context.SetMaxAlternates(0)?;
            native.grammar.ResetGrammar(language)?;
            for (index, phrase) in phrases.iter().enumerate() {
                let name = wide(&format!("rusty_command_{index}"));
                let utterance = wide(phrase);
                let mut initial = SPSTATEHANDLE(ptr::null_mut());
                native.grammar.GetRule(
                    PCWSTR(name.as_ptr()),
                    FIRST_RULE + index as u32,
                    (SPRAF_TopLevel.0 | SPRAF_Dynamic.0) as u32,
                    true,
                    &mut initial,
                )?;
                native.grammar.AddWordTransition(
                    initial,
                    SPSTATEHANDLE(ptr::null_mut()),
                    PCWSTR(utterance.as_ptr()),
                    w!(" "),
                    SPWT_LEXICAL,
                    1.0,
                    ptr::null(),
                )?;
            }
            if rejection {
                // A competing wildcard/garbage rule lets the acoustic model
                // reject unrelated utterances instead of forcing the nearest
                // literal command. SAPI's wildcard does not transcribe words;
                // it is never an actionable rule. Microsoft's desktop engine
                // supports the WildcardInCFG attribute.
                let mut initial = SPSTATEHANDLE(ptr::null_mut());
                native.grammar.GetRule(
                    w!("rusty_reject"),
                    REJECT_RULE,
                    (SPRAF_TopLevel.0 | SPRAF_Dynamic.0) as u32,
                    true,
                    &mut initial,
                )?;
                native.grammar.AddWordTransition(
                    initial,
                    SPSTATEHANDLE(ptr::null_mut()),
                    w!("..."),
                    PCWSTR::null(),
                    SPWT_LEXICAL,
                    1.0,
                    ptr::null(),
                )?;
            }
            native.grammar.Commit(0)?;
            if rejection && command_weight < 1.0 {
                // Bias uncertain results toward the harmless rejection rule.
                // All literal commands receive the same weight.
                let grammar2: ISpRecoGrammar2 = native.grammar.cast()?;
                for index in 0..phrases.len() {
                    grammar2.SetRuleWeight(
                        PCWSTR::null(),
                        FIRST_RULE + index as u32,
                        command_weight,
                    )?;
                }
            }
            native.context.SetNotifyWin32Event()?;
            native
                .context
                .SetInterest(speech_interest(), speech_interest())?;
            if rejection {
                native.grammar.SetRuleIdState(REJECT_RULE, SPRS_ACTIVE)?;
            }
            for index in 0..phrases.len() {
                native
                    .grammar
                    .SetRuleIdState(FIRST_RULE + index as u32, SPRS_ACTIVE)?;
            }
            native.recognizer.SetRecoState(SPRST_ACTIVE)?;
        }
        Ok(native)
    }
    fn wait(&self) -> Result<()> {
        // Notification wait, bounded to keep mpsc configuration responsive.
        unsafe { self.context.WaitForNotifyEvent(120)? };
        Ok(())
    }
    fn next_event(&self) -> Result<Option<SpeechEvent>> {
        let mut raw = SPEVENT::default();
        let mut fetched = 0;
        unsafe { self.context.GetEvents(1, &mut raw, &mut fetched)? };
        Ok((fetched == 1).then_some(SpeechEvent(raw)))
    }
    fn accepted(&self, event: &SpeechEvent, sensitivity: u8) -> bool {
        if event.kind() != SPEI_RECOGNITION.0 as u16
            || event.param_type() != SPET_LPARAM_IS_OBJECT.0
            || event.0.lParam.0 == 0
        {
            return false;
        }
        let excluded =
            SPREF_Emulated.0 | SPREF_FalseRecognition.0 | SPREF_Hypothesis.0 | SPREF_ReSent.0;
        if (event.0.wParam.0 & excluded as usize) != 0 {
            return false;
        }
        // Event owns original ref; QueryInterface makes a temporary extra ref.
        // Never request or log recognized text: exact literal grammar rule is the command.
        let raw = event.0.lParam.0 as *mut c_void;
        let unknown = ManuallyDrop::new(unsafe { IUnknown::from_raw(raw) });
        let Ok(result) = unknown.cast::<ISpRecoResult>() else {
            return false;
        };
        let Ok(phrase) = (unsafe { result.GetPhrase() }) else {
            return false;
        };
        let memory = ComMemory(phrase.cast());
        if memory.0.is_null() {
            return false;
        }
        let base = unsafe { &*phrase.cast::<SPPHRASE_50>() };
        let rule = &base.Rule;
        let count = rule.ulCountOfElements as usize;
        #[cfg(test)]
        if self.fixture_diagnostics && base.cbSize >= std::mem::size_of::<SPPHRASE_50>() as u32 {
            if count > 0
                && count <= MAX_WORDS
                && rule.ulFirstElement == 0
                && !base.pElements.is_null()
            {
                let elements = unsafe { std::slice::from_raw_parts(base.pElements, count) };
                let metrics: Vec<_> = elements
                    .iter()
                    .map(|e| (e.ActualConfidence, e.SREngineConfidence))
                    .collect();
                println!(
                    "synthetic rule={} categorical={} engine={:.4} words={:?}",
                    rule.ulId, rule.Confidence, rule.SREngineConfidence, metrics
                );
            } else {
                println!(
                    "synthetic rule={} categorical={} engine={:.4} count={}",
                    rule.ulId, rule.Confidence, rule.SREngineConfidence, count
                );
            }
        }
        if base.cbSize < std::mem::size_of::<SPPHRASE_50>() as u32
            || base.ullGrammarID != GRAMMAR_ID
            || rule.ulId < FIRST_RULE
            || rule.ulId >= FIRST_RULE + self.rule_count as u32
            || rule.ulFirstElement != 0
            || count == 0
            || count > MAX_WORDS
            || base.pElements.is_null()
        {
            return false;
        }
        let elements = unsafe { std::slice::from_raw_parts(base.pElements, count) };
        let mut scores = [0i8; MAX_WORDS];
        let mut engine_scores = [0.0f32; MAX_WORDS];
        for (i, element) in elements.iter().enumerate() {
            scores[i] = element.ActualConfidence;
            engine_scores[i] = element.SREngineConfidence;
        }
        let categorical = accepts_confidence(sensitivity, rule.Confidence, &scores[..count]);
        #[cfg(test)]
        if self.fixture_disable_engine_floor {
            return categorical;
        }
        categorical
            && accepts_engine_confidence(
                sensitivity,
                rule.SREngineConfidence,
                &engine_scores[..count],
            )
    }
}
impl Drop for NativeRecognition {
    fn drop(&mut self) {
        unsafe {
            let _ = self.recognizer.SetRecoState(SPRST_INACTIVE_WITH_PURGE);
            let _ = self.grammar.SetGrammarState(SPGS_DISABLED);
            let _ = self
                .context
                .SetAudioOptions(SPAO_NONE, &GUID::zeroed(), ptr::null());
        }
    }
}
struct Listener {
    // Drop all COM interfaces before the apartment.
    native: NativeRecognition,
    enumerator: IMMDeviceEnumerator,
    endpoint: String,
    follows_default: bool,
    _com: Apartment,
}
impl Listener {
    fn start(options: &VoiceOptions) -> Result<Self> {
        ensure!(options.enabled, "Voice clipping is disabled.");
        let com = Apartment::enter()?;
        let enumerator = create_enumerator()?;
        let mic = select_mic(&enumerator, options)?;
        let input: IUnknown = mic.token.cast()?;
        let native = NativeRecognition::start(&input, options)?;
        Ok(Self {
            native,
            enumerator,
            endpoint: mic.endpoint,
            follows_default: options.microphone.is_none(),
            _com: com,
        })
    }
    fn healthy(&self) -> Result<()> {
        let id = wide(&self.endpoint);
        let device = unsafe { self.enumerator.GetDevice(PCWSTR(id.as_ptr()))? };
        ensure!(is_microphone(&device)?, "Selected microphone disconnected.");
        if self.follows_default {
            ensure!(
                default_endpoint(&self.enumerator)?.eq_ignore_ascii_case(&self.endpoint),
                "Default microphone changed."
            );
        }
        let mut state = SPRST_INACTIVE;
        unsafe { self.native.recognizer.GetRecoState(&mut state)? };
        ensure!(
            state == SPRST_ACTIVE || state == SPRST_ACTIVE_ALWAYS,
            "Recognizer is not running."
        );
        Ok(())
    }
}

#[derive(Default)]
struct DetectionGate {
    last_accepted: Option<Instant>,
    test_deadline: Option<Instant>,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Detection {
    Clip,
    TestPassed,
    TestTimedOut,
    Suppressed,
}
impl DetectionGate {
    fn start_test(&mut self, now: Instant) {
        self.test_deadline = Some(now + TEST_DURATION);
    }
    fn testing(&self) -> bool {
        self.test_deadline.is_some()
    }
    fn test_timed_out(&mut self, now: Instant) -> bool {
        if self.test_deadline.is_some_and(|deadline| now >= deadline) {
            self.test_deadline = None;
            self.last_accepted = Some(now);
            true
        } else {
            false
        }
    }
    fn cancel_test(&mut self) {
        self.test_deadline = None;
    }
    fn detect(&mut self, now: Instant) -> Detection {
        if self.testing() {
            if self.test_timed_out(now) {
                return Detection::TestTimedOut;
            }
            self.test_deadline = None;
            self.last_accepted = Some(now);
            return Detection::TestPassed;
        }
        if self
            .last_accepted
            .is_some_and(|p| now.saturating_duration_since(p) < DEBOUNCE)
        {
            return Detection::Suppressed;
        }
        self.last_accepted = Some(now);
        Detection::Clip
    }
    fn suppress_for_resume(&mut self, now: Instant) {
        self.last_accepted = Some(now);
    }
}
fn state(on_event: &mut impl FnMut(VoiceEvent), status: VoiceStatus, text: &str) {
    on_event(VoiceEvent::State(status, text.to_owned()));
}
fn listening(on_event: &mut impl FnMut(VoiceEvent)) {
    state(
        on_event,
        VoiceStatus::Listening,
        "Listening on the selected microphone, offline.",
    );
}
fn unavailable(on_event: &mut impl FnMut(VoiceEvent)) {
    state(on_event, VoiceStatus::Unavailable,
        "Voice recognition unavailable. Check the selected microphone, Windows microphone access and English desktop speech recognition.");
}
fn changed(a: &VoiceOptions, b: &VoiceOptions) -> bool {
    a.enabled != b.enabled
        || a.microphone != b.microphone
        || a.phrase != b.phrase
        || a.sensitivity != b.sensitivity
}

pub fn run(rx: Receiver<VoiceCommand>, mut on_event: impl FnMut(VoiceEvent)) {
    let mut options = VoiceOptions::default();
    // Only an explicit enabled Configure command admits a microphone.
    options.enabled = false;
    let mut listener: Option<Listener> = None;
    let mut gate = DetectionGate::default();
    let mut pending = None;
    let mut retry_at = Instant::now();
    let mut backoff = Duration::from_secs(1);
    let mut health_at = Instant::now();
    let mut last_tick = Instant::now();
    let mut transient_until: Option<Instant> = None;
    let mut level_at = Instant::now();
    let mut last_level: Option<u8> = None;
    state(
        &mut on_event,
        VoiceStatus::Disabled,
        "Voice clipping is off.",
    );
    loop {
        let now = Instant::now();
        let command = if pending.is_some() {
            pending.take()
        } else if !options.enabled {
            // Completely disabled: no COM or polling; block until a command.
            match rx.recv() {
                Ok(c) => Some(c),
                Err(_) => break,
            }
        } else if listener.is_none() && now < retry_at {
            let duration = retry_at.saturating_duration_since(now);
            let duration = gate.test_deadline.map_or(duration, |deadline| {
                duration.min(deadline.saturating_duration_since(now))
            });
            match rx.recv_timeout(duration) {
                Ok(c) => Some(c),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match rx.try_recv() {
                Ok(c) => Some(c),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => break,
            }
        };
        if let Some(command) = command {
            match command {
                VoiceCommand::Shutdown => break,
                VoiceCommand::Configure(new_options) => {
                    if changed(&options, &new_options) {
                        listener.take();
                        options = new_options;
                        gate.cancel_test();
                        gate.suppress_for_resume(Instant::now());
                        transient_until = None;
                        retry_at = Instant::now();
                        backoff = Duration::from_secs(1);
                        last_level = None;
                        on_event(VoiceEvent::Level(None));
                        if !options.enabled {
                            state(
                                &mut on_event,
                                VoiceStatus::Disabled,
                                "Voice clipping is off. Microphone released.",
                            );
                        }
                    }
                }
                VoiceCommand::ScanDevices => {
                    on_event(VoiceEvent::Devices(scan_devices().unwrap_or_default()));
                }
                VoiceCommand::Test => {
                    if options.enabled {
                        gate.start_test(Instant::now());
                        transient_until = None;
                        retry_at = Instant::now();
                        state(
                            &mut on_event,
                            VoiceStatus::Testing,
                            "Say the clip command. No clip will be saved.",
                        );
                        if let Some(active) = listener.as_ref() {
                            // Drop queued recognition events made before Test.
                            for _ in 0..MAX_EVENTS_PER_WAKE {
                                match active.native.next_event() {
                                    Ok(Some(_)) => {}
                                    _ => break,
                                }
                            }
                        }
                    } else {
                        state(
                            &mut on_event,
                            VoiceStatus::Disabled,
                            "Enable voice clipping before testing.",
                        );
                    }
                }
            }
            continue;
        }
        let now = Instant::now();
        if gate.test_timed_out(now) {
            // Discard any utterance that began during Test; it must never clip.
            listener.take();
            last_level = None;
            on_event(VoiceEvent::Level(None));
            state(
                &mut on_event,
                VoiceStatus::TestTimedOut,
                "No clip command recognized in 10 seconds. No clip saved.",
            );
            transient_until = Some(now + Duration::from_secs(2));
            retry_at = now;
            backoff = Duration::from_secs(1);
        }
        if transient_until.is_some_and(|until| now >= until) {
            transient_until = None;
            if listener.is_some() && !gate.testing() {
                listening(&mut on_event);
            }
        }
        if !options.enabled {
            continue;
        }
        if listener.is_none() {
            if now < retry_at {
                continue;
            }
            if !gate.testing() && transient_until.is_none() {
                state(
                    &mut on_event,
                    VoiceStatus::Starting,
                    "Starting offline voice recognition.",
                );
            }
            match Listener::start(&options) {
                Ok(active) => {
                    listener = Some(active);
                    health_at = Instant::now() + DEVICE_CHECK;
                    last_tick = Instant::now();
                    backoff = Duration::from_secs(1);
                    if !gate.testing() && transient_until.is_none() {
                        listening(&mut on_event);
                    }
                }
                Err(_) => {
                    if !gate.testing() {
                        unavailable(&mut on_event);
                    }
                    retry_at = Instant::now() + backoff;
                    backoff = (backoff * 2).min(MAX_RETRY);
                    continue;
                }
            }
        }
        let Some(active) = listener.as_ref() else {
            continue;
        };
        // Disconnected/default-changed device or scheduler/sleep gap invalidates
        // this generation before we process queued detections.
        let now = Instant::now();
        let gap = now.saturating_duration_since(last_tick) > Duration::from_secs(5);
        let health = if now >= health_at {
            health_at = now + DEVICE_CHECK;
            active.healthy()
        } else {
            Ok(())
        };
        last_tick = now;
        let wait_result = if gap || health.is_err() {
            Err(anyhow::anyhow!("Voice stream interrupted."))
        } else {
            active.native.wait()
        };
        if wait_result.is_err()
            || Instant::now().saturating_duration_since(last_tick) > Duration::from_secs(5)
        {
            listener.take();
            gate.suppress_for_resume(Instant::now());
            last_level = None;
            on_event(VoiceEvent::Level(None));
            if !gate.testing() {
                unavailable(&mut on_event);
            }
            retry_at = Instant::now() + backoff;
            backoff = (backoff * 2).min(MAX_RETRY);
            continue;
        }
        match rx.try_recv() {
            Ok(command) => {
                pending = Some(command);
                continue;
            }
            Err(TryRecvError::Disconnected) => break,
            Err(TryRecvError::Empty) => {}
        }
        // Handle test deadline before any newly delivered speech events.
        let now = Instant::now();
        if gate.test_timed_out(now) {
            listener.take();
            last_level = None;
            on_event(VoiceEvent::Level(None));
            state(
                &mut on_event,
                VoiceStatus::TestTimedOut,
                "No clip command recognized in 10 seconds. No clip saved.",
            );
            transient_until = Some(now + Duration::from_secs(2));
            retry_at = now;
            continue;
        }
        let mut interrupted = false;
        let mut test_expired = false;
        let mut newest_level = None;
        for _ in 0..MAX_EVENTS_PER_WAKE {
            let event = match active.native.next_event() {
                Ok(Some(e)) => e,
                Ok(None) => break,
                Err(_) => {
                    interrupted = true;
                    break;
                }
            };
            if event.kind() == SPEI_END_SR_STREAM.0 as u16 {
                interrupted = true;
                break;
            }
            if event.kind() == SPEI_SR_AUDIO_LEVEL.0 as u16 {
                newest_level = Some(event.0.wParam.0.min(100) as u8);
            } else if active.native.accepted(&event, options.sensitivity) {
                // Prioritize queued control changes before emitting a command.
                match rx.try_recv() {
                    Ok(command) => {
                        pending = Some(command);
                        break;
                    }
                    Err(TryRecvError::Disconnected) => {
                        pending = Some(VoiceCommand::Shutdown);
                        break;
                    }
                    Err(TryRecvError::Empty) => {}
                }
                let detected_at = Instant::now();
                match gate.detect(detected_at) {
                    Detection::Clip => {
                        state(
                            &mut on_event,
                            VoiceStatus::Detected,
                            "Voice clip command detected.",
                        );
                        on_event(VoiceEvent::Clip(options.clone()));
                        transient_until = Some(detected_at + DEBOUNCE);
                    }
                    Detection::TestPassed => {
                        state(
                            &mut on_event,
                            VoiceStatus::TestPassed,
                            "Voice command recognized. No clip saved.",
                        );
                        transient_until = Some(detected_at + DEBOUNCE);
                    }
                    Detection::TestTimedOut => {
                        test_expired = true;
                        break;
                    }
                    Detection::Suppressed => {}
                }
            }
        }
        if test_expired {
            listener.take();
            last_level = None;
            on_event(VoiceEvent::Level(None));
            state(
                &mut on_event,
                VoiceStatus::TestTimedOut,
                "No clip command recognized in 10 seconds. No clip saved.",
            );
            transient_until = Some(Instant::now() + Duration::from_secs(2));
            retry_at = Instant::now();
            backoff = Duration::from_secs(1);
            continue;
        }
        if interrupted {
            listener.take();
            gate.suppress_for_resume(Instant::now());
            last_level = None;
            on_event(VoiceEvent::Level(None));
            if !gate.testing() {
                unavailable(&mut on_event);
            }
            retry_at = Instant::now() + backoff;
            backoff = (backoff * 2).min(MAX_RETRY);
            continue;
        }
        if let Some(level) = newest_level {
            let now = Instant::now();
            if level_at <= now && last_level != Some(level) {
                last_level = Some(level);
                level_at = now + Duration::from_millis(200);
                on_event(VoiceEvent::Level(Some(level)));
            }
        }
    }
    drop(listener);
    on_event(VoiceEvent::Level(None));
    state(
        &mut on_event,
        VoiceStatus::Disabled,
        "Voice clipping stopped.",
    );
}

/// Evaluation only: broader offline dictation over a synthetic read-only WAV.
/// Production never loads dictation. The returned hypothesis is matched and
/// discarded in memory, never recorded, stored, logged or sent.
#[cfg(test)]
fn recognize_dictation_fixture(input: &IUnknown, options: &VoiceOptions) -> Result<bool> {
    let phrases = command_phrases(&options.phrase)?;
    let (token, _) = offline_engine()?;
    let recognizer: ISpRecognizer =
        unsafe { CoCreateInstance(&SpInprocRecognizer, None, CLSCTX_INPROC_SERVER)? };
    unsafe {
        recognizer.SetRecognizer(&token)?;
        recognizer.SetRecoState(SPRST_INACTIVE_WITH_PURGE)?;
        recognizer.SetPropertyNum(SPPROP_ADAPTATION_ON, 0)?;
        recognizer.SetInput(input, true)?;
    }
    let context = unsafe { recognizer.CreateRecoContext()? };
    let grammar = unsafe { context.CreateGrammar(GRAMMAR_ID)? };
    let native = NativeRecognition {
        grammar,
        context,
        recognizer,
        rule_count: 0,
        fixture_diagnostics: false,
        fixture_disable_engine_floor: false,
    };
    unsafe {
        native
            .context
            .SetAudioOptions(SPAO_NONE, &GUID::zeroed(), ptr::null())?;
        native.context.SetMaxAlternates(0)?;
        native.grammar.LoadDictation(PCWSTR::null(), SPLO_STATIC)?;
        native.context.SetNotifyWin32Event()?;
        native
            .context
            .SetInterest(speech_interest(), speech_interest())?;
        native.grammar.SetDictationState(SPRS_ACTIVE)?;
        native.recognizer.SetRecoState(SPRST_ACTIVE)?;
    }
    let deadline = Instant::now() + Duration::from_secs(12);
    let mut matched = false;
    while Instant::now() < deadline {
        native.wait()?;
        for _ in 0..MAX_EVENTS_PER_WAKE {
            let Some(event) = native.next_event()? else {
                break;
            };
            if event.kind() == SPEI_END_SR_STREAM.0 as u16 {
                ensure!(
                    event.0.lParam.0 as i32 >= 0,
                    "Offline dictation stream failed."
                );
                return Ok(matched);
            }
            if event.kind() != SPEI_RECOGNITION.0 as u16
                || event.param_type() != SPET_LPARAM_IS_OBJECT.0
                || event.0.lParam.0 == 0
                || event.0.wParam.0
                    & (SPREF_Emulated.0
                        | SPREF_FalseRecognition.0
                        | SPREF_Hypothesis.0
                        | SPREF_ReSent.0) as usize
                    != 0
            {
                continue;
            }
            let unknown =
                ManuallyDrop::new(unsafe { IUnknown::from_raw(event.0.lParam.0 as *mut c_void) });
            let Ok(result) = unknown.cast::<ISpRecoResult>() else {
                continue;
            };
            let mut display = PWSTR::null();
            if unsafe { result.GetText(0, u32::MAX, true, &mut display, None) }.is_ok() {
                if let Ok(text) = owned_string(display) {
                    // Do not log/retain a transcript even in fixture mode.
                    matched |= phrases.contains(&normalize_phrase(&text));
                }
            } else if !display.0.is_null() {
                drop(ComMemory(display.0.cast()));
            }
        }
    }
    bail!("Offline synthetic dictation did not complete before timeout.")
}

/// Test-only: exact production grammar and confidence gate, read-only generated
/// WAV input, no microphone, no real clip or audio retention.
#[cfg(test)]
pub(crate) fn recognize_wav_fixture(
    path: &std::path::Path,
    options: &VoiceOptions,
) -> Result<bool> {
    use std::os::windows::ffi::OsStrExt;
    ensure!(path.is_file(), "Synthetic WAV fixture is missing.");
    let _com = Apartment::enter()?;
    let stream: ISpStream = unsafe { CoCreateInstance(&SpStream, None, CLSCTX_INPROC_SERVER)? };
    let file: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    unsafe { stream.BindToFile(PCWSTR(file.as_ptr()), SPFM_OPEN_READONLY, None, None, 0)? };
    let input: IUnknown = stream.cast()?;
    if std::env::var_os("RUSTYCLIP_TEST_VOICE_DICTATION").is_some() {
        return recognize_dictation_fixture(&input, options);
    }
    // Comparison mode is compiled only into test binaries and this read-only
    // WAV fixture function; production always enables the rejection rule.
    let rejection = std::env::var_os("RUSTYCLIP_TEST_VOICE_NO_REJECTION").is_none();
    let weight = std::env::var("RUSTYCLIP_TEST_VOICE_COMMAND_WEIGHT")
        .ok()
        .and_then(|v| v.parse::<f32>().ok())
        .filter(|v| *v > 0.0 && *v <= 1.0)
        .unwrap_or(0.2);
    let mut native = NativeRecognition::start_with_rejection(&input, options, rejection, weight)?;
    native.fixture_diagnostics = std::env::var_os("RUSTYCLIP_TEST_VOICE_DIAGNOSTICS").is_some();
    native.fixture_disable_engine_floor =
        std::env::var_os("RUSTYCLIP_TEST_VOICE_NO_ENGINE_FLOOR").is_some();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut accepted = false;
    while Instant::now() < deadline {
        native.wait()?;
        for _ in 0..MAX_EVENTS_PER_WAKE {
            let Some(event) = native.next_event()? else {
                break;
            };
            if native.accepted(&event, options.sensitivity) {
                accepted = true;
            }
            if event.kind() == SPEI_END_SR_STREAM.0 as u16 {
                ensure!(
                    event.0.lParam.0 as i32 >= 0,
                    "Offline synthetic recognition stream failed."
                );
                return Ok(accepted);
            }
        }
    }
    bail!("Offline synthetic recognition did not complete before timeout.")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_grammar_is_literal_bounded_and_deduplicated() -> Result<()> {
        let phrases = command_phrases("Hey Rusty, clip that.")?;
        assert!(phrases.contains(&"hey rusty clip that".to_owned()));
        assert!(phrases.contains(&"rusty clip that".to_owned()));
        assert!(phrases.contains(&"hey rustyclip clip that".to_owned()));
        assert_eq!(
            command_phrases("Save my replay!")?
                .last()
                .map(String::as_str),
            Some("save my replay")
        );
        assert_eq!(normalize_phrase("Don't clip / [that]"), "don't clip that");
        assert!(command_phrases("...").is_err());
        assert!(command_phrases(&"a".repeat(121)).is_err());
        assert!(command_phrases("oops\ncommand").is_err());
        Ok(())
    }
    #[test]
    fn confidence_gate_is_conservative_and_sensitive() {
        assert!(!accepts_confidence(100, -1, &[1, 1, 1]));
        assert!(!accepts_confidence(65, 0, &[0, -1, 0]));
        assert!(accepts_confidence(65, 0, &[0, 0, 0]));
        assert!(!accepts_confidence(15, 0, &[1, 1, 1]));
        assert!(accepts_confidence(15, 1, &[1, 0, 1]));
        assert!(accepts_confidence(95, 1, &[0, -1, 0]));
        assert!(!accepts_confidence(95, 1, &[-1, -1, 1]));
        assert!(!accepts_confidence(95, 1, &[127]));
        assert!(!accepts_confidence(95, 1, &[]));
    }
    #[test]
    fn engine_confidence_floor_rejects_one_uncertain_word_and_invalid_scores() {
        assert!(accepts_engine_confidence(65, 0.96, &[0.95, 0.95, 0.95]));
        assert!(!accepts_engine_confidence(65, 0.96, &[0.95, 0.90, 0.95]));
        assert!(!accepts_engine_confidence(100, 0.99, &[0.99, f32::NAN]));
        assert!(!accepts_engine_confidence(100, 0.99, &[0.99, -1.0]));
        assert!(!accepts_engine_confidence(100, 0.99, &[0.99, 0.90]));
        assert!(!accepts_engine_confidence(0, 0.94, &[0.95, 0.95, 0.95]));
    }
    #[test]
    fn debounce_and_test_never_clip_a_test_command() {
        let now = Instant::now();
        let mut gate = DetectionGate::default();
        assert_eq!(gate.detect(now), Detection::Clip);
        assert_eq!(
            gate.detect(now + Duration::from_secs(2)),
            Detection::Suppressed
        );
        assert_eq!(gate.detect(now + DEBOUNCE), Detection::Clip);
        gate.start_test(now + Duration::from_secs(4));
        assert_eq!(
            gate.detect(now + Duration::from_secs(5)),
            Detection::TestPassed
        );
        assert_eq!(
            gate.detect(now + Duration::from_secs(6)),
            Detection::Suppressed
        );
        assert_eq!(gate.detect(now + Duration::from_secs(8)), Detection::Clip);
        gate.start_test(now + Duration::from_secs(9));
        assert!(gate.test_timed_out(now + Duration::from_secs(19)));
        assert_eq!(
            gate.detect(now + Duration::from_secs(20)),
            Detection::Suppressed
        );
        gate.start_test(now + Duration::from_secs(21));
        assert_eq!(
            gate.detect(now + Duration::from_secs(31)),
            Detection::TestTimedOut
        );
        assert_eq!(
            gate.detect(now + Duration::from_secs(32)),
            Detection::Suppressed
        );
    }
    #[test]
    fn disabled_worker_never_opens_recognizer_or_tests_microphone() {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(VoiceCommand::Test).unwrap();
        tx.send(VoiceCommand::Shutdown).unwrap();
        let mut events = Vec::new();
        run(rx, |event| events.push(event));
        assert!(events.iter().all(|e| matches!(
            e,
            VoiceEvent::State(VoiceStatus::Disabled, _) | VoiceEvent::Level(None)
        )));
    }
    #[test]
    fn known_loopback_labels_are_disallowed() {
        for label in [
            "Stereo Mix (Realtek)",
            "Cable Output (VB Audio)",
            "Loopback device",
            "What U Hear",
        ] {
            assert!(!microphone_label(label));
        }
        assert!(microphone_label("Microphone Array (Realtek)"));
    }
    #[test]
    #[ignore = "requires generated synthetic WAV fixtures from RUSTYCLIP_VOICE_FIXTURE_DIR; never uses a microphone"]
    fn native_offline_synthetic_wav_gate() -> Result<()> {
        let dir = std::env::var_os("RUSTYCLIP_VOICE_FIXTURE_DIR")
            .map(std::path::PathBuf::from)
            .context("set RUSTYCLIP_VOICE_FIXTURE_DIR")?;
        let options = VoiceOptions {
            enabled: true,
            sensitivity: 65,
            ..VoiceOptions::default()
        };
        let mut errors = Vec::new();
        for voice in 0..2 {
            for (kind, count, expected) in [('p', 3, true), ('n', 7, false)] {
                for i in 1..=count {
                    let name = format!("v{voice}-{kind}{i}.wav");
                    let start = Instant::now();
                    let actual = recognize_wav_fixture(&dir.join(&name), &options)?;
                    println!(
                        "{name}: expected={expected} actual={actual} elapsed_ms={}",
                        start.elapsed().as_millis()
                    );
                    if actual != expected {
                        errors.push(name);
                    }
                }
            }
        }
        ensure!(
            errors.is_empty(),
            "Synthetic voice classification mismatches: {:?}",
            errors
        );
        Ok(())
    }
}

//! Opt-in offline Vosk speech recognition. Continuous grammar prefilter;
//! unrestricted whole-utterance verification only on a candidate.
//! C signatures: https://github.com/alphacep/vosk-api/blob/master/src/vosk_api.h
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    ffi::{c_char, c_int, c_void, CStr, CString, OsString},
    fs::{self, File, OpenOptions},
    io::Read,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Component, Path, PathBuf, Prefix},
    ptr::{self, NonNull},
};
use windows_sys::Win32::{
    Foundation::{FreeLibrary, HMODULE},
    Storage::FileSystem::{
        GetDriveTypeW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
    },
    System::LibraryLoader::{
        GetModuleFileNameW, GetModuleHandleW, GetProcAddress, LoadLibraryExW,
        LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
    },
};
const SAMPLE_RATE: usize = 16_000;
const CHUNK_FRAMES: usize = 320;
const MAX_PCM: usize = SAMPLE_RATE * 12;
const MAX_JSON_BYTES: usize = 64 * 1024;
const MAX_WORDS: usize = 192;

// Exact reviewed Windows x64 Vosk 0.3.45 runtime and small-en-us-0.15 model.
// Verify every file before loading ANY native code.
const PINNED_FILES: &[(&str, u64, &str)] = &[
    (
        "bin/libvosk.dll",
        26447872,
        "9331c2f6a32cf77141af27c9750e79532718f51bbc2e3cea3c60f14ca4251e4e",
    ),
    (
        "bin/libgcc_s_seh-1.dll",
        606425,
        "201bf8a54ebb490f93ea4beb20740a483bf67036b90b5720f32d0c746a72d1e9",
    ),
    (
        "bin/libstdc++-6.dll",
        26619146,
        "a1d96a848a567d7657e152cfe92e2fd62da412968cc11ec8bdb04bf20ebc5747",
    ),
    (
        "bin/libwinpthread-1.dll",
        366907,
        "92caeb8a4ea281c674003462a233f3b445b685b0a6f93eb11254feda2dda9cde",
    ),
    (
        "model/am/final.mdl",
        15962575,
        "75370a0137f9daf8f469dedd7daa4513ae7a621f03240c6e512e2b50b656a7b6",
    ),
    (
        "model/conf/mfcc.conf",
        131,
        "1e2228006d01d805ad1c267fee9f79709ca87ac51bd82b0e3f5c69ba543f0fc4",
    ),
    (
        "model/conf/model.conf",
        290,
        "8f14cb1eeb07c762c371db648c6be688d347236155ca0f64fb13b6567a8ce81f",
    ),
    (
        "model/graph/disambig_tid.int",
        102,
        "9ad87cc166d0998f08f758f47a6223a120dfffcbee805c4849c3aa5e6bb3c0fc",
    ),
    (
        "model/graph/Gr.fst",
        24013795,
        "023c8b7e30704a9e37765c635c252e608a02f361235bf94abdcf2a5225d85b20",
    ),
    (
        "model/graph/HCLr.fst",
        22416994,
        "5caafba3081e1646545ac6bff0dd7a318e53dcbdc86f237909ce1d2ac1293d34",
    ),
    (
        "model/graph/phones/word_boundary.int",
        1761,
        "da199d9c991e0e84681ddbb34627b915b26302d50a8fdaa23c51e2bc3a50b5c3",
    ),
    (
        "model/ivector/final.dubm",
        168048,
        "8c5d7dd69d2122313baaf19f61f35dd3fa18b70c62ac0687e311e1c46e6daca7",
    ),
    (
        "model/ivector/final.ie",
        8288887,
        "3f37faf90c375b9e4740b569398b5829ed9cc07d19be6d441f72c3b71d7efcc6",
    ),
    (
        "model/ivector/final.mat",
        44975,
        "ddd83586dc5f928cda8738b922c85ffe38fc789cb5f9151a712ca12f37265382",
    ),
    (
        "model/ivector/global_cmvn.stats",
        1080,
        "33be09afcc80059847a275c3d043b51f1ab954c7c2438ddbbf4745e8ba144ff9",
    ),
    (
        "model/ivector/online_cmvn.conf",
        95,
        "a2f3571754b64297cb7efb2e7ca3df61995c5a45fcbb97188f90613552bb2dfe",
    ),
    (
        "model/ivector/splice.conf",
        35,
        "9f0c5f7c82d18eaf25d8bce470efa9f7741f88411fe428774bc0a9bb69a24756",
    ),
    (
        "model/README",
        199,
        "c0cf286e4f7783306c5f6469b37db69228fb16803b03cae661edb2d7bba64ebb",
    ),
];
const PINNED_DIRS: &[&str] = &[
    "bin",
    "model",
    "model/am",
    "model/conf",
    "model/graph",
    "model/graph/phones",
    "model/ivector",
];
const DLL_ORDER: &[&str] = &[
    "libwinpthread-1.dll",
    "libgcc_s_seh-1.dll",
    "libstdc++-6.dll",
    "libvosk.dll",
];

pub fn default_pack() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("Cannot locate executable for voice component.")?;
    Ok(exe
        .parent()
        .context("Cannot locate executable directory.")?
        .join("VoicePack"))
}

fn ordinary_dos_path(path: &Path) -> Result<()> {
    let mut parts = path.components();
    let drive = match parts.next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => letter,
            _ => bail!("VoicePack must be on a local disk."),
        },
        _ => bail!("VoicePack must have an absolute local path."),
    };
    ensure!(
        matches!(parts.next(), Some(Component::RootDir))
            && parts.all(|part| matches!(part, Component::Normal(_))),
        "VoicePack must have an ordinary absolute local path."
    );
    let root = [u16::from(drive), b':' as u16, b'\\' as u16, 0];
    ensure!(
        matches!(unsafe { GetDriveTypeW(root.as_ptr()) }, 2 | 3),
        "VoicePack must be on a local disk."
    );
    Ok(())
}
fn ordinary_directory(path: &Path) -> Result<()> {
    let metadata = path
        .symlink_metadata()
        .context("VoicePack directory is missing.")?;
    ensure!(
        metadata.is_dir() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "VoicePack cannot contain redirected directories."
    );
    Ok(())
}
fn lock_directory(path: &Path, inside_pack: bool) -> Result<File> {
    ordinary_directory(path)?;
    let share = if inside_pack {
        FILE_SHARE_READ
    } else {
        FILE_SHARE_READ | FILE_SHARE_WRITE
    };
    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(share)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .context("Cannot secure VoicePack directory.")?;
    let metadata = file
        .metadata()
        .context("Cannot inspect VoicePack directory.")?;
    ensure!(
        metadata.is_dir() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "VoicePack cannot contain redirected directories."
    );
    Ok(file)
}
fn check_directory_entries(pack: &Path, dir: &str) -> Result<()> {
    let relative = Path::new(dir);
    let known: BTreeSet<_> = PINNED_DIRS
        .iter()
        .map(|path| Path::new(path))
        .chain(PINNED_FILES.iter().map(|(path, _, _)| Path::new(path)))
        .filter(|path| path.parent() == Some(relative))
        .filter_map(|path| path.file_name().map(OsString::from))
        .collect();
    let mut actual = BTreeSet::new();
    for entry in fs::read_dir(pack.join(relative)).context("Cannot list VoicePack files.")? {
        let name = entry
            .context("Cannot inspect VoicePack entry.")?
            .file_name();
        ensure!(
            known.contains(&name),
            "VoicePack contains unexpected files."
        );
        actual.insert(name);
    }
    ensure!(actual == known, "VoicePack is incomplete.");
    Ok(())
}
fn check_file(path: &Path, size: u64, sha: &str) -> Result<File> {
    let before = path
        .symlink_metadata()
        .context("A required VoicePack file is missing.")?;
    ensure!(
        before.file_type().is_file()
            && before.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
            && before.len() == size,
        "VoicePack contains a modified or redirected file."
    );
    // Deny writes/delete while native code uses the verified path; no final
    // reparse traversal even if the lexical check races replacement.
    let mut file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .context("Cannot secure a VoicePack file.")?;
    let metadata = file
        .metadata()
        .context("Cannot inspect a VoicePack file.")?;
    ensure!(
        metadata.file_type().is_file()
            && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
            && metadata.len() == size,
        "VoicePack contains a modified or redirected file."
    );
    let mut digest = Sha256::new();
    let mut count = 0u64;
    let mut block = [0u8; 64 * 1024];
    loop {
        let bytes = file
            .read(&mut block)
            .context("Cannot verify a VoicePack file.")?;
        if bytes == 0 {
            break;
        }
        count += bytes as u64;
        ensure!(count <= size, "VoicePack file changed during verification.");
        digest.update(&block[..bytes]);
    }
    ensure!(
        count == size && format!("{:x}", digest.finalize()) == sha,
        "VoicePack integrity verification failed."
    );
    Ok(file)
}
struct PackGuard {
    root: PathBuf,
    _directories: Vec<File>,
    _files: Vec<File>,
}
impl PackGuard {
    fn verify(pack: &Path) -> Result<Self> {
        ordinary_dos_path(pack)?;
        #[cfg(not(test))]
        ensure!(
            pack == default_pack()?,
            "VoicePack must be beside the running executable."
        );
        let mut ancestors: Vec<_> = pack.ancestors().filter(|path| path.is_absolute()).collect();
        ancestors.reverse();
        let mut directories = Vec::new();
        for ancestor in ancestors {
            ordinary_directory(ancestor)?;
            if ancestor.parent().is_some() {
                directories.push(lock_directory(ancestor, ancestor == pack)?);
            }
        }
        for dir in PINNED_DIRS {
            directories.push(lock_directory(&pack.join(dir), true)?);
        }
        for dir in PINNED_DIRS {
            check_directory_entries(pack, dir)?;
        }
        let mut files = Vec::with_capacity(PINNED_FILES.len());
        for &(name, size, hash) in PINNED_FILES {
            files.push(check_file(&pack.join(name), size, hash)?);
        }
        for dir in PINNED_DIRS {
            check_directory_entries(pack, dir)?;
        }
        Ok(Self {
            root: pack.to_owned(),
            _directories: directories,
            _files: files,
        })
    }
    fn bin(&self) -> PathBuf {
        self.root.join("bin")
    }
    fn model(&self) -> PathBuf {
        self.root.join("model")
    }
}
fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}
fn verify_module_path(handle: HMODULE, expected: &Path) -> Result<()> {
    let mut buf = vec![0u16; 32_768];
    let length = unsafe { GetModuleFileNameW(handle, buf.as_mut_ptr(), buf.len() as u32) } as usize;
    ensure!(
        length > 0 && length < buf.len(),
        "Cannot verify a loaded VoicePack module."
    );
    let actual = PathBuf::from(OsString::from_wide(&buf[..length]))
        .canonicalize()
        .context("Cannot verify native voice module.")?;
    let expected = expected
        .canonicalize()
        .context("Cannot verify native voice component.")?;
    ensure!(
        actual == expected,
        "A conflicting native voice library is already loaded."
    );
    Ok(())
}
struct Module(HMODULE);
impl Drop for Module {
    fn drop(&mut self) {
        unsafe { FreeLibrary(self.0) };
    }
}
struct Modules(Vec<Module>);
impl Drop for Modules {
    fn drop(&mut self) {
        while self.0.pop().is_some() {}
    }
}
impl Modules {
    fn load(pack: &PackGuard) -> Result<Self> {
        let bin = pack.bin();
        // Windows may reuse an already loaded dependency by base name.
        for name in DLL_ORDER {
            let basename = wide(Path::new(name));
            let handle = unsafe { GetModuleHandleW(basename.as_ptr()) };
            if !handle.is_null() {
                verify_module_path(handle, &bin.join(name))?;
            }
        }
        let mut loaded = Self(Vec::with_capacity(DLL_ORDER.len()));
        for name in DLL_ORDER {
            check_directory_entries(&pack.root, "bin")?;
            let path = bin.join(name);
            let name_w = wide(&path);
            let handle = unsafe {
                LoadLibraryExW(
                    name_w.as_ptr(),
                    ptr::null_mut(),
                    LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
                )
            };
            ensure!(
                !handle.is_null(),
                "Cannot load verified offline voice runtime."
            );
            let module = Module(handle);
            verify_module_path(module.0, &path)?;
            loaded.0.push(module);
        }
        Ok(loaded)
    }
    fn vosk(&self) -> Result<HMODULE> {
        self.0
            .last()
            .map(|module| module.0)
            .context("Offline voice runtime unavailable.")
    }
}
type ModelNew = unsafe extern "C" fn(*const c_char) -> *mut c_void;
type ModelFree = unsafe extern "C" fn(*mut c_void);
type ModelFindWord = unsafe extern "C" fn(*mut c_void, *const c_char) -> c_int;
type RecognizerNew = unsafe extern "C" fn(*mut c_void, f32) -> *mut c_void;
type RecognizerNewGrammar = unsafe extern "C" fn(*mut c_void, f32, *const c_char) -> *mut c_void;
type RecognizerFree = unsafe extern "C" fn(*mut c_void);
type RecognizerSetWords = unsafe extern "C" fn(*mut c_void, c_int);
type RecognizerAccept = unsafe extern "C" fn(*mut c_void, *const i16, c_int) -> c_int;
type RecognizerResult = unsafe extern "C" fn(*mut c_void) -> *const c_char;
type RecognizerReset = unsafe extern "C" fn(*mut c_void);
type SetLogLevel = unsafe extern "C" fn(c_int);
struct Api {
    model_new: ModelNew,
    model_free: ModelFree,
    model_find_word: ModelFindWord,
    recognizer_new: RecognizerNew,
    recognizer_new_grammar: RecognizerNewGrammar,
    recognizer_free: RecognizerFree,
    recognizer_set_words: RecognizerSetWords,
    recognizer_accept: RecognizerAccept,
    recognizer_result: RecognizerResult,
    recognizer_final_result: RecognizerResult,
    recognizer_reset: RecognizerReset,
    _modules: Modules,
}
impl Api {
    fn load(pack: &PackGuard) -> Result<Self> {
        let modules = Modules::load(pack)?;
        let handle = modules.vosk()?;
        macro_rules! symbol {
            ($name:literal, $kind:ty) => {{
                let name = concat!($name, "\0");
                let address = unsafe { GetProcAddress(handle, name.as_ptr()) }
                    .context("Verified voice runtime has an incompatible native API.")?;
                // This is the reviewed Vosk C ABI, not a generic guessed signature.
                unsafe {
                    std::mem::transmute::<unsafe extern "system" fn() -> isize, $kind>(address)
                }
            }};
        }
        let set_log: SetLogLevel = symbol!("vosk_set_log_level", SetLogLevel);
        unsafe { set_log(-1) };
        Ok(Self {
            model_new: symbol!("vosk_model_new", ModelNew),
            model_free: symbol!("vosk_model_free", ModelFree),
            model_find_word: symbol!("vosk_model_find_word", ModelFindWord),
            recognizer_new: symbol!("vosk_recognizer_new", RecognizerNew),
            recognizer_new_grammar: symbol!("vosk_recognizer_new_grm", RecognizerNewGrammar),
            recognizer_free: symbol!("vosk_recognizer_free", RecognizerFree),
            recognizer_set_words: symbol!("vosk_recognizer_set_words", RecognizerSetWords),
            recognizer_accept: symbol!("vosk_recognizer_accept_waveform_s", RecognizerAccept),
            recognizer_result: symbol!("vosk_recognizer_result", RecognizerResult),
            recognizer_final_result: symbol!("vosk_recognizer_final_result", RecognizerResult),
            recognizer_reset: symbol!("vosk_recognizer_reset", RecognizerReset),
            _modules: modules,
        })
    }
}
struct Model {
    raw: NonNull<c_void>,
    free: ModelFree,
}
impl Model {
    fn new(api: &Api, path: &Path) -> Result<Self> {
        let text = path
            .to_str()
            .context("VoicePack model path is not representable.")?;
        let path = CString::new(text).map_err(|_| anyhow!("Invalid VoicePack model path."))?;
        let raw = NonNull::new(unsafe { (api.model_new)(path.as_ptr()) })
            .context("Cannot start the verified offline speech model.")?;
        Ok(Self {
            raw,
            free: api.model_free,
        })
    }
    fn contains_word(&self, api: &Api, word: &str) -> Result<bool> {
        let word = CString::new(word).map_err(|_| anyhow!("Invalid voice phrase."))?;
        Ok(unsafe { (api.model_find_word)(self.raw.as_ptr(), word.as_ptr()) } > 0)
    }
}
impl Drop for Model {
    fn drop(&mut self) {
        unsafe { (self.free)(self.raw.as_ptr()) }
    }
}
struct Recognizer {
    raw: NonNull<c_void>,
    free: RecognizerFree,
}
impl Recognizer {
    fn new(api: &Api, model: &Model, grammar: Option<&CString>) -> Result<Self> {
        let handle = unsafe {
            match grammar {
                Some(grammar) => (api.recognizer_new_grammar)(
                    model.raw.as_ptr(),
                    SAMPLE_RATE as f32,
                    grammar.as_ptr(),
                ),
                None => (api.recognizer_new)(model.raw.as_ptr(), SAMPLE_RATE as f32),
            }
        };
        let raw = NonNull::new(handle).context("Cannot start offline voice recognition.")?;
        let recognizer = Self {
            raw,
            free: api.recognizer_free,
        };
        unsafe {
            (api.recognizer_set_words)(
                recognizer.raw.as_ptr(),
                if grammar.is_none() { 1 } else { 0 },
            )
        };
        Ok(recognizer)
    }
    fn accept(&self, api: &Api, pcm: &[i16]) -> Result<bool> {
        debug_assert!(pcm.len() <= CHUNK_FRAMES);
        if pcm.is_empty() {
            return Ok(false);
        }
        match unsafe {
            (api.recognizer_accept)(self.raw.as_ptr(), pcm.as_ptr(), pcm.len() as c_int)
        } {
            0 => Ok(false),
            1 => Ok(true),
            _ => bail!("Offline speech recognition could not process audio."),
        }
    }
    fn result(&self, api: &Api, eof: bool) -> Result<Recognition> {
        let raw = unsafe {
            if eof {
                (api.recognizer_final_result)(self.raw.as_ptr())
            } else {
                (api.recognizer_result)(self.raw.as_ptr())
            }
        };
        ensure!(
            !raw.is_null(),
            "Offline voice recognizer returned no valid result."
        );
        // The verified C API owns the NUL-terminated buffer. Read/parse before
        // another decoder call; never log native text or serde parse contents.
        let bytes = unsafe { CStr::from_ptr(raw) }.to_bytes();
        ensure!(
            bytes.len() <= MAX_JSON_BYTES,
            "Offline voice result exceeded its bound."
        );
        let result: Recognition = serde_json::from_slice(bytes)
            .map_err(|_| anyhow!("Offline voice recognizer returned invalid data."))?;
        ensure!(
            result.result.len() <= MAX_WORDS,
            "Offline voice result exceeded its bound."
        );
        Ok(result)
    }
    fn reset(&self, api: &Api) {
        unsafe { (api.recognizer_reset)(self.raw.as_ptr()) }
    }
}
impl Drop for Recognizer {
    fn drop(&mut self) {
        unsafe { (self.free)(self.raw.as_ptr()) }
    }
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct Recognition {
    text: String,
    result: Vec<Word>,
}
#[derive(Deserialize)]
struct Word {
    word: String,
    conf: f32,
}

fn normalize(text: &str) -> String {
    fn push_word(out: &mut String, word: &mut String) {
        if word.is_empty() {
            return;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        // One explicit brand alias; no fuzzy/prefix or substring matching.
        out.push_str(if word.as_str() == "rustyclip" {
            "rusty clip"
        } else {
            word.as_str()
        });
        word.clear();
    }
    let mut out = String::new();
    let mut word = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch.is_alphanumeric() {
            word.extend(ch.to_lowercase());
        } else if matches!(ch, '\'' | '\u{2019}')
            && !word.is_empty()
            && chars.peek().is_some_and(|next| next.is_alphanumeric())
        {
            word.push('\'');
        } else {
            push_word(&mut out, &mut word);
        }
    }
    push_word(&mut out, &mut word);
    out
}
fn valid_result_text(text: &str) -> bool {
    !text.contains(['[', ']', '<', '>']) && !text.chars().any(|ch| ch.is_control())
}
fn allowlist(phrase: &str) -> Result<Vec<String>> {
    ensure!(
        phrase.chars().count() <= 120
            && (3..=120).contains(&phrase.trim_matches(' ').chars().count())
            && phrase.chars().filter(|ch| ch.is_alphanumeric()).count() >= 3
            && phrase.chars().all(|ch| ch.is_alphanumeric()
                || matches!(ch, ' ' | '\'' | '\u{2019}' | '-' | '.' | ',' | '!' | '?')),
        "Voice clip phrase must be 3-120 characters of plain words and punctuation."
    );
    let custom = normalize(phrase);
    ensure!(
        !custom.is_empty() && custom.split_whitespace().count() <= 32,
        "Voice clip phrase must contain up to 32 words."
    );
    let mut phrases = vec![
        "hey rusty clip that".to_owned(),
        "rusty clip that".to_owned(),
        "hey rusty clip clip that".to_owned(),
        custom,
    ];
    phrases.sort();
    phrases.dedup();
    Ok(phrases)
}
fn exact_match(text: &str, allowed: &[String]) -> bool {
    if !valid_result_text(text) {
        return false;
    }
    let normalized = normalize(text);
    allowed.iter().any(|phrase| phrase == &normalized)
}
fn confidence_floor(sensitivity: u8) -> f32 {
    // More sensitive -> lower but strictly positive word-confidence floor.
    0.15 + 0.60 * (100.0 - f32::from(sensitivity.clamp(1, 100))) / 99.0
}
fn append_verified(whole: &mut String, result: Recognition, confidence: f32) -> bool {
    if !valid_result_text(&result.text) {
        return false;
    }
    let text = normalize(&result.text);
    if text.is_empty() {
        return result.result.is_empty();
    }
    if result.result.is_empty() {
        return false;
    }
    let mut words = String::new();
    for word in result.result {
        if !valid_result_text(&word.word)
            || !word.conf.is_finite()
            || !(confidence..=1.0).contains(&word.conf)
        {
            return false;
        }
        let normalized = normalize(&word.word);
        if normalized.is_empty() {
            return false;
        }
        if !words.is_empty() {
            words.push(' ');
        }
        words.push_str(&normalized);
    }
    if words != text {
        return false;
    }
    if !whole.is_empty() {
        whole.push(' ');
    }
    whole.push_str(&text);
    whole.chars().count() <= 256
}
struct UtteranceAudio {
    samples: Vec<i16>,
    overflowed: bool,
}
impl Default for UtteranceAudio {
    fn default() -> Self {
        Self {
            samples: Vec::with_capacity(MAX_PCM),
            overflowed: false,
        }
    }
}
impl UtteranceAudio {
    fn push(&mut self, pcm: &[i16]) {
        if self.overflowed {
            return;
        }
        if pcm.len() > MAX_PCM.saturating_sub(self.samples.len()) {
            self.samples.fill(0);
            self.samples.clear();
            // The suffix of an oversized utterance cannot itself activate.
            self.overflowed = true;
            return;
        }
        self.samples.extend_from_slice(pcm);
    }
    fn clear(&mut self) {
        self.samples.fill(0);
        self.samples.clear();
        self.overflowed = false;
    }
}
impl Drop for UtteranceAudio {
    fn drop(&mut self) {
        self.clear();
    }
}

// Thread-confined; declaration order releases recognizer -> model -> API
// libraries -> pack locks. Full decoder is lazy and released per candidate.
pub struct VoskListener {
    gate: Recognizer,
    model: Model,
    api: Api,
    _pack: PackGuard,
    allowed: Vec<String>,
    confidence: f32,
    audio: UtteranceAudio,
}
impl VoskListener {
    pub fn open(pack: &Path, phrase: &str, sensitivity: u8) -> Result<Self> {
        ensure!(
            (1..=100).contains(&sensitivity),
            "Voice sensitivity must be between 1 and 100."
        );
        let allowed = allowlist(phrase)?;
        let pack = PackGuard::verify(pack)?;
        let api = Api::load(&pack)?;
        let model = Model::new(&api, &pack.model())?;
        // Never allow the grammar builder silently to discard an OOV word.
        for phrase in &allowed {
            for word in phrase.split_whitespace() {
                ensure!(
                    model.contains_word(&api, word)?,
                    "Voice clip phrase contains a word unavailable in the offline English model."
                );
            }
        }
        let mut grammar_phrases = allowed.clone();
        if model.contains_word(&api, "rustyclip")? {
            grammar_phrases.push("hey rustyclip clip that".into());
        }
        grammar_phrases.push("[unk]".into());
        let grammar = CString::new(serde_json::to_string(&grammar_phrases)?)
            .map_err(|_| anyhow!("Invalid offline speech grammar."))?;
        let gate = Recognizer::new(&api, &model, Some(&grammar))?;
        Ok(Self {
            gate,
            model,
            api,
            _pack: pack,
            allowed,
            confidence: confidence_floor(sensitivity),
            audio: UtteranceAudio::default(),
        })
    }

    /// Signed 16kHz mono PCM. Never activate on a partial decoder result.
    pub fn feed(&mut self, pcm: &[i16]) -> Result<bool> {
        let result = self.feed_inner(pcm);
        if result.is_err() {
            let _ = self.reset();
        }
        result
    }
    fn feed_inner(&mut self, pcm: &[i16]) -> Result<bool> {
        let mut matched = false;
        for chunk in pcm.chunks(CHUNK_FRAMES) {
            self.audio.push(chunk);
            if self.gate.accept(&self.api, chunk)? {
                let endpoint = self.verify_endpoint(false);
                self.audio.clear();
                matched |= endpoint?;
            }
        }
        Ok(matched)
    }
    /// EOF fixture finalization only. Always reset, even after an error.
    pub fn finish(&mut self) -> Result<bool> {
        let result = self.verify_endpoint(true);
        self.reset()?;
        result
    }
    pub fn reset(&mut self) -> Result<()> {
        self.audio.clear();
        self.gate.reset(&self.api);
        Ok(())
    }
    fn verify_endpoint(&self, eof: bool) -> Result<bool> {
        let prefilter = self.gate.result(&self.api, eof)?;
        if self.audio.overflowed
            || self.audio.samples.is_empty()
            || !exact_match(&prefilter.text, &self.allowed)
        {
            return Ok(false);
        }
        // Confirm all PCM since the grammar endpoint, not a trailing portion.
        let verifier = Recognizer::new(&self.api, &self.model, None)?;
        let mut whole = String::new();
        for chunk in self.audio.samples.chunks(CHUNK_FRAMES) {
            if verifier.accept(&self.api, chunk)? {
                let result = verifier.result(&self.api, false)?;
                if !append_verified(&mut whole, result, self.confidence) {
                    return Ok(false);
                }
            }
        }
        let last = verifier.result(&self.api, true)?;
        if !append_verified(&mut whole, last, self.confidence) {
            return Ok(false);
        }
        Ok(exact_match(&whole, &self.allowed))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_aliases_and_custom_phrase_never_match_surrounding_conversation() {
        let allowed = allowlist("Save my replay now.").unwrap();
        assert_eq!(allowed.len(), 4);
        for good in [
            "Hey Rusty, clip that!",
            "rusty clip that",
            "hey rusty clip clip that",
            "hey rustyclip clip that",
            "SAVE MY REPLAY NOW",
        ] {
            assert!(exact_match(good, &allowed), "{good}");
        }
        for negative in [
            "please hey rusty clip that",
            "hey rusty clip that later",
            "hey rusty skip that",
            "[unk] hey rusty clip that",
            "<unk> rusty clip that",
            "save my replay",
            "save my replay now thanks",
            "",
        ] {
            assert!(!exact_match(negative, &allowed), "{negative}");
        }
        assert_eq!(normalize("Don't-save RustyClip"), "don't save rusty clip");
        assert!(allowlist("x").is_err());
        assert!(allowlist("voice\ncommand").is_err());
        assert!(allowlist("https://bad").is_err());
    }
    #[test]
    fn confirmation_needs_every_word_and_finite_confidence() {
        let allowed = allowlist("Hey Rusty, clip that.").unwrap();
        let floor = confidence_floor(65);
        assert!(confidence_floor(1) > floor);
        assert!(floor > confidence_floor(100));
        assert!(floor > 0.0);
        let words = |value: f32| {
            ["hey", "rusty", "clip", "that"]
                .into_iter()
                .map(|word| Word {
                    word: word.into(),
                    conf: value,
                })
                .collect()
        };
        let mut accepted = String::new();
        assert!(append_verified(
            &mut accepted,
            Recognition {
                text: "hey rusty clip that".into(),
                result: words(floor),
            },
            floor
        ));
        assert!(exact_match(&accepted, &allowed));
        for conf in [floor - 0.01, f32::NAN, f32::INFINITY, 1.1] {
            assert!(!append_verified(
                &mut String::new(),
                Recognition {
                    text: "hey rusty clip that".into(),
                    result: words(conf),
                },
                floor
            ));
        }
        assert!(!append_verified(
            &mut String::new(),
            Recognition {
                text: "hey rusty clip that".into(),
                result: Vec::new(),
            },
            floor
        ));
        assert!(!append_verified(
            &mut String::new(),
            Recognition {
                text: "hey rusty clip that later".into(),
                result: words(1.0),
            },
            floor
        ));
    }
    #[test]
    fn oversized_utterance_cannot_activate_its_suffix() {
        let mut audio = UtteranceAudio::default();
        audio.push(&vec![9; MAX_PCM]);
        assert_eq!(audio.samples.len(), MAX_PCM);
        audio.push(&[7]);
        assert!(audio.overflowed);
        assert!(audio.samples.is_empty());
        audio.push(&[3; CHUNK_FRAMES]);
        assert!(audio.samples.is_empty());
        audio.clear();
        audio.push(&[2; CHUNK_FRAMES]);
        assert!(!audio.overflowed);
        assert_eq!(audio.samples.len(), CHUNK_FRAMES);
    }
    #[test]
    fn pack_rejects_missing_extra_and_unpinned_entries_without_loading_dlls() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let pack = temp.path().join("VoicePack");
        assert!(PackGuard::verify(&pack).is_err());
        for dir in PINNED_DIRS {
            fs::create_dir_all(pack.join(dir))?;
        }
        for &(name, _, _) in PINNED_FILES {
            fs::write(pack.join(name), b"")?;
        }
        assert!(PackGuard::verify(&pack).is_err());
        fs::write(pack.join("bin/extra.dll"), b"")?;
        assert!(check_directory_entries(&pack, "bin").is_err());
        assert!(PackGuard::verify(&pack).is_err());
        Ok(())
    }
    #[test]
    fn pinned_manifest_has_unique_files_exact_hash_lengths_and_topology() {
        let mut paths = BTreeSet::new();
        assert_eq!(PINNED_FILES.len(), 18);
        for &(path, size, hash) in PINNED_FILES {
            assert!(paths.insert(path));
            assert!(size > 0);
            assert_eq!(hash.len(), 64);
            assert!(hash.bytes().all(|ch| ch.is_ascii_hexdigit()));
            let parent = Path::new(path).parent().unwrap();
            assert!(PINNED_DIRS.iter().any(|dir| Path::new(dir) == parent));
        }
        for name in DLL_ORDER {
            assert!(PINNED_FILES
                .iter()
                .any(|(path, _, _)| Path::new(path) == Path::new("bin").join(name)));
        }
    }
    #[test]
    #[ignore = "requires explicit verified RUSTYCLIP_TEST_VOSK_PACK"]
    fn native_silence_endpoints_and_reset_are_safe() -> Result<()> {
        let pack = std::env::var_os("RUSTYCLIP_TEST_VOSK_PACK")
            .map(PathBuf::from)
            .context("Explicit test VoicePack required.")?;
        let mut listener = VoskListener::open(&pack, "Hey Rusty, clip that.", 65)?;
        let pcm = [0i16; CHUNK_FRAMES];
        for _ in 0..750 {
            assert!(!listener.feed(&pcm)?);
        }
        assert!(!listener.finish()?);
        listener.reset()?;
        assert!(!listener.feed(&pcm)?);
        assert!(!listener.finish()?);
        Ok(())
    }
}

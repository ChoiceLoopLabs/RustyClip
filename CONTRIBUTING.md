# Build, test and contribute

Windows 10/11 x64, stable Rust 1.92+ and the MSVC C++ Build Tools are recommended. Use the checked-in Cargo.lock. For a compatible Windows FFmpeg build, place ffmpeg.exe/ffprobe.exe/ffplay.exe in PATH or in a portable Tools folder and inspect enabled encoders with ffmpeg -encoders.

In PowerShell:

    cargo fmt --all -- --check
    cargo check --locked --all-targets
    cargo clippy --locked --all-targets
    cargo test --locked --all-targets
    cargo build --locked --release

The executable is target/release/rimfall-clip.exe. Use the --doctor mode with a disposable absolute RIMFALL_CLIP_HOME; never run development binaries against an existing profile. Actual playback/recording, hardware encoders, display capture, native window controls, hotkeys and OAuth consent must be tested separately on Windows with the intended device. Do not record a real desktop, upload a private clip, or publish a share link as part of CI. Use fixtures and mock endpoints.

Keep changes focused. Respect security checks and least privilege; do not disable certificate validation, anti-cheat protection, OS security, or hardware safeguards. Never add private account data or recordings to Git commits. Use Git status --ignored to check ignored paths before committing.

See OAUTH.md for publisher OAuth configuration and public-release gates. The workflow is manually triggered and uploads a test artifact without publishing releases, tags, Pages or packages.
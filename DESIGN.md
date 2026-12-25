# RustyClip design - library-first clear glass

Independent native Rust/egui implementation of a compact recording dashboard influenced by the publicly documented Medal desktop information architecture. RustyClip branding and supported capabilities only. No copied source/assets, extra network requests, simulated social features or unrelated account functionality.

- Library opens first; a 43 DIP icon rail and compact floating native-glass status capsule replace oversized chrome. Settings gear anchors at the bottom, game/artwork and audio details are recoverable from the recording dropdown. Controls reflect actual recorder state.
- Date-grouped, virtualized four-column thumbnail library (responsive), local/Drive state, search and sort, existing safe context actions. Neutral low-alpha surfaces and restrained card outlines; true Windows compositor Acrylic with accessible solid fallback.
- Settings left navigation by recording, cloud/storage and app sections; clip preview with right inspector, scrub timeline, and actual local playback, trim/export and sharing actions. No unsupported editor effects or claims.
- The dashboard retains actual recording, export, storage, uploader, auth, hotkey, catalog and native-player controls. The 0.11.7 reliability fixes are documented in the changelog; no new dependencies or remote services. Retain privacy protections, user preferences and reduced-motion/performance paths.

## Medal Dark palette
Exact opaque palette sampled from public Medal desktop documentation: #000000 canvas, #161617 chrome/rail/card, #1F1F20 toolbar/footer/popup, #282829 inner popup, #0D0D0E field, #313131 border, #3F3F40 active rail, #2E2E2F selected controls, #FFFFFF text and #B3B1B6 muted text. Lime #BFF83E is reserved for appropriate secondary status and explicit link CTA; red semantic warning only. Capsule geometry/motion preserved with subdued charcoal rim. Liquid Glass, Frosted Glass and solid alternatives remain selectable; no reference screenshots or assets included in application.

## Focused usability cleanup
After the exact palette review, remove repetitive card-detail labels and redundant navigation/copy, show a truthful filtered clip count and searchable fields, truncate long footer status with full accessible label and tooltip, retain meaningful paused/error and safety information. Group headers and recorder dropdown remain; settings retain all controls and warning messages. Improve Medal error-label contrast by using white text with semantic red dot/icon; avoid green-filled chrome. Toasts classify disconnected/not-connected as warnings, and honor reduced-motion without fade. The presentation remains independent of recorder and account state; 0.11.7 backend reliability fixes are documented in the changelog.

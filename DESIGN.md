# Dashboard design

Mode: Operate. The surface is for a quick glance between games on a dark Windows desktop. Black graphite is the ground; the edges are smoked silver glass. A restrained cool accent identifies recorder state and focus instead of tinting every control.

- Lead with the rolling replay and a single obvious clip action. Its remaining space, keyboard shortcut, and actual readiness should be legible before setup details.
- Keep routine commands secondary and use Win32 button semantics, readable labels, and focus rings.
- Expose the local/Drive mode separately from the transient status line. Never invent device status, clips, or throughput values.
- Prefer the Windows native dark frame and system backdrop when supported. Draw dark fallback surfaces without making normal Windows 10 use dependent on blur.
- Hide on close, reopen via the tray or Start, and keep recording status truthful across pause/recovery.

\n## Studio visual direction (0.3)\n\nMedal-inspired, not Medal-branded. Use black #0F1014, neutral sidebar #14151B, card #1B1D26, hover #232633, and amber #F5C518 as the primary action, with red or green only for real status. Studio closes independently from the recorder.\n
---
name: macSFTP
description: A precision macOS SFTP workspace where files, transfers, and trust decisions stay visible.
colors:
  accent: "#2563eb"
  accent-dark: "#3b82f6"
  text-on-accent: "#ffffff"
  background: "#fcfcfd"
  surface: "#f3f4f6"
  elevated-surface: "#ffffff"
  background-dark: "#111214"
  surface-dark: "#17191c"
  elevated-surface-dark: "#1f2226"
  border: "#e2e4e8"
  border-dark: "#282b30"
  border-focus: "#2563eb"
  border-focus-dark: "#4f8ff7"
  text: "#111318"
  text-dark: "#edeef0"
  text-muted: "#646973"
  text-muted-dark: "#8b919a"
  text-disabled: "#a1a7b3"
  text-disabled-dark: "#4d5259"
  element-hover: "rgba(20, 24, 31, 0.045)"
  element-hover-dark: "rgba(226, 230, 238, 0.055)"
  element-active: "rgba(20, 24, 31, 0.08)"
  element-active-dark: "rgba(226, 230, 238, 0.095)"
  element-selected: "rgba(37, 99, 235, 0.11)"
  element-selected-dark: "rgba(59, 130, 246, 0.15)"
  error: "#dc2626"
  error-dark: "#ef4444"
  warning: "#d97706"
  warning-dark: "#f59e0b"
  success: "#16a34a"
  success-dark: "#22c55e"
  info: "#0284c7"
  info-dark: "#38bdf8"
typography:
  display: { fontFamily: ".SystemUIFont", fontSize: "22px", fontWeight: 700, lineHeight: 1.1 }
  brand: { fontFamily: ".SystemUIFont", fontSize: "18px", fontWeight: 500, lineHeight: 1.2 }
  title: { fontFamily: ".SystemUIFont", fontSize: "15px", fontWeight: 600, lineHeight: 1.2 }
  heading: { fontFamily: ".SystemUIFont", fontSize: "13px", fontWeight: 600, lineHeight: 1.3 }
  body: { fontFamily: ".SystemUIFont", fontSize: "13px", fontWeight: 400, lineHeight: 1.35 }
  body-medium: { fontFamily: ".SystemUIFont", fontSize: "13px", fontWeight: 500, lineHeight: 1.35 }
  secondary: { fontFamily: ".SystemUIFont", fontSize: "12px", fontWeight: 400, lineHeight: 1.35 }
  label: { fontFamily: ".SystemUIFont", fontSize: "11px", fontWeight: 500, lineHeight: 1.2 }
  control: { fontFamily: ".SystemUIFont", fontSize: "11.375px", fontWeight: 400, lineHeight: 1.25 }
  mono: { fontFamily: "Menlo", fontSize: "11px", fontWeight: 400, lineHeight: 1.25 }
  shortcut: { fontFamily: "Menlo", fontSize: "12px", fontWeight: 400, lineHeight: 1.25 }
rounded:
  control: "6px"
  card: "10px"
  pill: "9999px"
sizes:
  tab-bar-height: "36px"
  path-bar-height: "34px"
  table-header-height: "28px"
  file-row-height: "28px"
  transfer-row-height: "46px"
  status-bar-height: "26px"
  button-height: "26px"
  icon-button: "26x22px"
  text-field-height: "19.5px"
  tab-active-height: "28px"
  modal-width: "480px"
  palette-width: "560px"
---

# Design System: macSFTP

## Direction: Precision Developer Workbench

macSFTP uses a high-contrast, restrained developer-tool aesthetic across the native GPUI app (`crates/ui`, `crates/app`), the product website (`website/`), and the static UI explorations in `prototypes/` (`prototypes/tokens.css` is a preview copy of these tokens):

- **Stepped neutral surfaces**: Dark mode uses Carbon Zinc (`#111214` canvas, `#17191c` chrome, `#1f2226` elevated overlays, `#282b30` hairlines); Light mode uses Architectural Stone (`#fcfcfd` canvas, `#f3f4f6` chrome, `#ffffff` elevated overlays, `#e2e4e8` hairlines).
- **Single calibrated accent**: Cobalt (`#3b82f6` dark / `#2563eb` light) is reserved for primary actions, focus indicators, folders, active sorting, and 2px left selection bars.
- **Hairlines over heavy chrome**: Regions separate with 1px borders or subtle surface tint; modal metadata blocks use `surface` fill without nested card borders.
- **Fixed-meaning status colors**: `error`, `warning`, `success`, and `info` never change semantic role and always pair with text or shape.
- **Server card labels**: Settings server cards mark route and transport with text plus a tinted chip. Direct is neutral, Jump Host blue, ProxyCommand purple, SSH teal, and Tailscale rose. These chips are category labels, not status.

## Motion & Accessibility

- Motion is state-driven via `gpui_kit::base::motion` (300ms drawer spring, 150ms overlay fade-in with instant dismiss, 200ms progress smoothing, 900ms busy spinner) and honors `prefers-reduced-motion`.
- Every icon-only button carries a tooltip/label; lists, headers, and status bars expose structured accessibility roles and keyboard navigation.

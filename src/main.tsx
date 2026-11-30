import React from "react";
import ReactDOM from "react-dom/client";
import App from "./App";
import ScreenAssist from "./components/ScreenAssist";
import ScreenMarks from "./components/ScreenMarks";
import ErrorBoundary from "./components/ErrorBoundary";
import { ToastProvider } from "./lib/toast";
import { applyTheme } from "./lib/themes";
import { loadSettings } from "./lib/settings";

// `crypto.randomUUID` only exists in a secure context (HTTPS / localhost). When
// the app is served to a phone over plain http://<lan-ip>, it's undefined and the
// app would crash on startup (blank page). Polyfill it via getRandomValues, which
// IS available over HTTP, so ids/sessions/docs work everywhere.
if (typeof crypto !== "undefined" && typeof crypto.randomUUID !== "function") {
  (crypto as any).randomUUID = function randomUUID(): string {
    const b = crypto.getRandomValues(new Uint8Array(16));
    b[6] = (b[6] & 0x0f) | 0x40; // version 4
    b[8] = (b[8] & 0x3f) | 0x80; // variant
    const h = Array.from(b, (x) => x.toString(16).padStart(2, "0"));
    return `${h[0]}${h[1]}${h[2]}${h[3]}-${h[4]}${h[5]}-${h[6]}${h[7]}-${h[8]}${h[9]}-${h[10]}${h[11]}${h[12]}${h[13]}${h[14]}${h[15]}`;
  };
}

// The Screen Assist overlay is a second window running the SAME bundle, told
// apart by a query flag. One bundle rather than a second entry point keeps the
// build simple and means the overlay shares the app's settings and helpers
// verbatim — but it must NOT mount App, which would run a whole second copy of
// the workspace, its sync and its timers behind a transparent window.
// Screen Assist runs as TWO extra windows off the same bundle: a full-screen
// drawing layer that never takes a click, and a small bar that does. One bundle
// keeps the build simple and lets both share the app's settings verbatim —
// but neither may mount App, which would run a second copy of the whole
// workspace, its sync and its timers behind a transparent window.
const overlay = new URLSearchParams(window.location.search).get("overlay");
// The main window takes its theme before the first paint, so it never flashes
// the default colours. The overlay windows are transparent and keep their own.
if (!overlay) {
  const s = loadSettings();
  applyTheme(s.themeId);
}

if (overlay) document.documentElement.dataset.overlay = overlay;

// Phone: an open on-screen keyboard covers the bottom of the page without
// shrinking it (iOS never resizes the layout viewport), which hid the terminal's
// key bar and the line being typed. Size and place the app to the part of the
// screen the keyboard leaves visible instead.
if (!overlay && !("__TAURI_INTERNALS__" in window) && window.visualViewport) {
  const vv = window.visualViewport;
  document.documentElement.dataset.phoneFit = "";
  const root = document.documentElement.style;
  const fit = () => {
    root.setProperty("--app-h", `${Math.round(vv.height)}px`);
    root.setProperty("--app-top", `${Math.round(vv.offsetTop)}px`);
  };
  vv.addEventListener("resize", fit);
  vv.addEventListener("scroll", fit);
  fit();
}

ReactDOM.createRoot(document.getElementById("root") as HTMLElement).render(
  <React.StrictMode>
    <ErrorBoundary>
      {overlay === "marks" ? (
        <ScreenMarks />
      ) : overlay === "bar" ? (
        <ScreenAssist />
      ) : (
        <ToastProvider>
          <App />
        </ToastProvider>
      )}
    </ErrorBoundary>
  </React.StrictMode>,
);

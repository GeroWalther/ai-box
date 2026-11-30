// The Mac's screen, on the phone.
//
// Two ways to use it, on one page:
//   * by hand — a live picture of the Mac (refreshed every few seconds), tap to
//     click where you tapped, type into whatever has focus, press keys and
//     shortcuts, scroll; pinch (or − / +) to zoom into the picture;
//   * by asking — "open Mail and archive the top three": Screen Assist runs on
//     the Mac exactly as it does from the hotkey, and the screenshot here
//     follows it step by step.
//
// Turn the phone sideways (or tap ⤢) for full screen: the Mac fills the phone,
// with the controls in slim rails beside it and the panels as a sheet.
//
// Only offered over the companion server: on the Mac itself, this would be a
// picture of the window you are already looking at.
import { useCallback, useEffect, useLayoutEffect, useRef, useState, type ReactElement } from "react";
import { createPortal } from "react-dom";
import {
  captureScreen,
  controlClick,
  controlKey,
  controlSystem,
  controlScroll,
  controlType,
  screenSize,
} from "../lib/api";
import { ask } from "../lib/screenAssist";
import Markdown from "./Markdown";
import type { Step } from "../lib/control";
import type { Settings } from "../lib/settings";

type TapMode = "look" | "click" | "double" | "right";
type Panel = "keys" | "shortcuts" | "ask";

const TAP_MODES: { key: TapMode; label: string }[] = [
  { key: "look", label: "Look" },
  { key: "click", label: "Click" },
  { key: "double", label: "Double" },
  { key: "right", label: "Right" },
];

const PANELS: { key: Panel; label: string }[] = [
  { key: "keys", label: "Keys" },
  { key: "shortcuts", label: "Shortcuts" },
  { key: "ask", label: "Ask AI" },
];

/** The keys pressed often enough to sit one tap away. */
const KEYS: { combo: string; label: string }[] = [
  { combo: "return", label: "Return" },
  { combo: "escape", label: "Esc" },
  { combo: "tab", label: "Tab" },
  { combo: "delete", label: "⌫" },
  { combo: "left", label: "←" },
  { combo: "up", label: "↑" },
  { combo: "down", label: "↓" },
  { combo: "right", label: "→" },
  { combo: "cmd+space", label: "⌘ Space" },
  { combo: "cmd+tab", label: "⌘ Tab" },
];

interface Shortcut {
  label: string;
  combo: string;
  keys: string;
  /** Asked before pressing: things that are annoying to undo from a phone. */
  confirm?: string;
  special?: "newDesktop" | "missionControl";
}

const SHORTCUTS: { group: string; items: Shortcut[] }[] = [
  {
    group: "Desktops & windows",
    items: [
      { label: "Previous desktop", combo: "ctrl+left", keys: "⌃←" },
      { label: "Next desktop", combo: "ctrl+right", keys: "⌃→" },
      { label: "Mission Control (F3)", combo: "", keys: "F3", special: "missionControl" },
      { label: "New desktop", combo: "", keys: "F3 then +", special: "newDesktop" },
      { label: "This app's windows", combo: "ctrl+down", keys: "⌃↓" },
      { label: "Show desktop", combo: "f11", keys: "F11" },
      { label: "Next window of this app", combo: "cmd+grave", keys: "⌘`" },
      { label: "Minimize window", combo: "cmd+m", keys: "⌘M" },
      { label: "Full screen on / off", combo: "ctrl+cmd+f", keys: "⌃⌘F" },
    ],
  },
  {
    group: "Apps",
    items: [
      { label: "Spotlight", combo: "cmd+space", keys: "⌘Space" },
      { label: "Switch app", combo: "cmd+tab", keys: "⌘Tab" },
      { label: "Hide app", combo: "cmd+h", keys: "⌘H" },
      { label: "New window", combo: "cmd+n", keys: "⌘N" },
      { label: "Quit app", combo: "cmd+q", keys: "⌘Q", confirm: "Quit the app in front on the Mac?" },
      { label: "Force quit…", combo: "cmd+alt+escape", keys: "⌥⌘⎋" },
    ],
  },
  {
    group: "Browser & tabs",
    items: [
      { label: "New tab", combo: "cmd+t", keys: "⌘T" },
      { label: "Close tab / window", combo: "cmd+w", keys: "⌘W" },
      { label: "Reopen closed tab", combo: "cmd+shift+t", keys: "⇧⌘T" },
      { label: "Next tab", combo: "ctrl+tab", keys: "⌃Tab" },
      { label: "Previous tab", combo: "ctrl+shift+tab", keys: "⌃⇧Tab" },
      { label: "Address bar", combo: "cmd+l", keys: "⌘L" },
      { label: "Reload", combo: "cmd+r", keys: "⌘R" },
      { label: "Back", combo: "cmd+[", keys: "⌘[" },
      { label: "Forward", combo: "cmd+]", keys: "⌘]" },
      { label: "Zoom in", combo: "cmd+=", keys: "⌘+" },
      { label: "Zoom out", combo: "cmd+minus", keys: "⌘−" },
    ],
  },
  {
    group: "Editing",
    items: [
      { label: "Copy", combo: "cmd+c", keys: "⌘C" },
      { label: "Paste", combo: "cmd+v", keys: "⌘V" },
      { label: "Cut", combo: "cmd+x", keys: "⌘X" },
      { label: "Undo", combo: "cmd+z", keys: "⌘Z" },
      { label: "Redo", combo: "cmd+shift+z", keys: "⇧⌘Z" },
      { label: "Select all", combo: "cmd+a", keys: "⌘A" },
      { label: "Find", combo: "cmd+f", keys: "⌘F" },
      { label: "Save", combo: "cmd+s", keys: "⌘S" },
    ],
  },
  {
    group: "Move around",
    items: [
      { label: "Page up", combo: "pageup", keys: "⇞" },
      { label: "Page down", combo: "pagedown", keys: "⇟" },
      { label: "To the top", combo: "cmd+up", keys: "⌘↑" },
      { label: "To the bottom", combo: "cmd+down", keys: "⌘↓" },
      { label: "Start of line", combo: "cmd+left", keys: "⌘←" },
      { label: "End of line", combo: "cmd+right", keys: "⌘→" },
    ],
  },
];

/** How often the picture refreshes. It is always live, except while the AI
 *  runs (each of its steps refreshes it) or the page is in the background. */
const LIVE_MS = 2500;
/** How long after an action before looking again, so the Mac has reacted. */
const SETTLE_MS = 600;
/** Steps shown while a run's list is collapsed. */
const STEPS_SHOWN = 3;
const MAX_ZOOM = 5;
/** A phone on its side: the screen fills it without being asked. */
const LANDSCAPE_PHONE = "(orientation: landscape) and (max-height: 540px)";

const wait = (ms: number) => new Promise((r) => setTimeout(r, ms));
const clamp = (v: number, lo: number, hi: number) => Math.min(hi, Math.max(lo, v));
const errText = (e: unknown) => String(e).replace(/^Error:\s*/, "");

export default function ScreenRemote({ settings }: { settings: Settings }) {
  const [shot, setShot] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [hint, setHint] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const [mode, setMode] = useState<TapMode>("look");
  const [mark, setMark] = useState<{ x: number; y: number } | null>(null);
  const [text, setText] = useState("");
  const [busy, setBusy] = useState(false);
  const lastPoint = useRef<{ x: number; y: number } | null>(null);
  const size = useRef<[number, number] | null>(null);
  const shotDims = useRef("");

  // Layout
  const [panel, setPanel] = useState<Panel>("keys");
  const [full, setFull] = useState(false);
  const [sheet, setSheet] = useState<Panel | null>(null);
  const autoFull = useRef(false);
  const [filter, setFilter] = useState("");

  // Asking
  const [request, setRequest] = useState("");
  const [running, setRunning] = useState(false);
  const [steps, setSteps] = useState<{ step: Step; done: boolean }[]>([]);
  const [allSteps, setAllSteps] = useState(false);
  const [answer, setAnswer] = useState<string | null>(null);
  const stopRef = useRef(false);
  const history = useRef<{ q: string; a: string }[]>([]);

  // One capture at a time: the live refresh, a tap and the agent can all want a new
  // picture at once, and the Mac only needs to take one.
  const inFlight = useRef<Promise<void> | null>(null);
  const refresh = useCallback((): Promise<void> => {
    if (inFlight.current) return inFlight.current;
    setLoading(true);
    const p = captureScreen()
      .then((b64) => {
        setShot(`data:image/jpeg;base64,${b64}`);
        setError(null);
      })
      .catch((e) => {
        setError(errText(e));
      })
      .finally(() => {
        setLoading(false);
        inFlight.current = null;
      });
    inFlight.current = p;
    return p;
  }, []);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  // Always live. Paused while the AI runs (its steps refresh the picture, and
  // an extra capture would make its overlay blink) and while the phone shows
  // another app or is locked; back in front, the picture catches up at once.
  useEffect(() => {
    if (running) return;
    const t = setInterval(() => {
      if (document.visibilityState === "visible") void refresh();
    }, LIVE_MS);
    const onShow = () => {
      if (document.visibilityState === "visible") void refresh();
    };
    document.addEventListener("visibilitychange", onShow);
    return () => {
      clearInterval(t);
      document.removeEventListener("visibilitychange", onShow);
    };
  }, [running, refresh]);

  // Sideways → full screen; upright again → back, unless ⤢ put it there.
  useEffect(() => {
    const mq = window.matchMedia(LANDSCAPE_PHONE);
    const sync = () => {
      if (mq.matches) {
        setFull((f) => {
          if (!f) autoFull.current = true;
          return true;
        });
      } else if (autoFull.current) {
        autoFull.current = false;
        setFull(false);
      }
    };
    sync();
    mq.addEventListener("change", sync);
    return () => mq.removeEventListener("change", sync);
  }, []);

  function enterFull() {
    autoFull.current = false;
    setFull(true);
    // Android / iPad hide the browser's own bars this way; iPhone Safari has
    // no element full screen, and the fixed overlay is the best it gets.
    document.documentElement.requestFullscreen?.().catch(() => {});
  }

  function exitFull() {
    autoFull.current = false;
    setFull(false);
    setSheet(null);
    if (document.fullscreenElement) void document.exitFullscreen().catch(() => {});
  }

  /** A new picture with different dimensions: the Mac's display may have changed. */
  function onShotSize(w: number, h: number) {
    const dims = `${w}x${h}`;
    if (dims !== shotDims.current) {
      shotDims.current = dims;
      size.current = null;
    }
  }

  async function points(fx: number, fy: number): Promise<{ x: number; y: number }> {
    if (!size.current) size.current = await screenSize();
    const [w, h] = size.current;
    return { x: fx * w, y: fy * h };
  }

  /** Do something to the Mac, then look at what it did. */
  async function act(work: () => Promise<unknown>) {
    setBusy(true);
    try {
      await work();
      await wait(SETTLE_MS);
      await refresh();
    } catch (e) {
      setError(errText(e));
    } finally {
      setBusy(false);
    }
  }

  function onTap(fx: number, fy: number) {
    if (mode === "look" || busy || running) return;
    setHint(null);
    setMark({ x: fx, y: fy });
    setTimeout(() => setMark(null), 900);
    void act(async () => {
      const p = await points(fx, fy);
      lastPoint.current = p;
      await controlClick(p.x, p.y, mode === "right" ? "right" : "left", mode === "double" ? 2 : 1);
    });
  }

  function scroll(dy: number) {
    void act(async () => {
      const p = lastPoint.current ?? (await points(0.5, 0.5));
      await controlScroll(p.x, p.y, 0, dy);
    });
  }

  function sendText() {
    const t = text;
    if (!t) return;
    setText("");
    void act(() => controlType(t));
  }

  async function runShortcut(s: Shortcut) {
    if (s.confirm && !window.confirm(s.confirm)) return;
    if (full) setSheet(null); // show what it did
    if (s.special === "missionControl") {
      setHint("Mission Control (F3)");
      await act(missionControl);
      return;
    }
    if (s.special === "newDesktop") {
      // macOS has no key for a new desktop: open Mission Control, whose
      // Spaces bar has the + at the top right.
      await act(missionControl);
      setMode("click");
      setHint("Mission Control is open: tap + at the top right to add a desktop.");
      return;
    }
    setHint(`${s.label} (${s.keys})`);
    await act(() => controlKey(s.combo));
  }

  /** What the F3 key does. Opened as the Mission Control app: a posted F3 is
   *  not the keyboard's Mission Control key, and a posted ⌃↑ is unreliable. */
  const missionControl = () => controlSystem("open_app", "Mission Control");

  async function run() {
    const q = request.trim();
    if (!q || running) return;
    stopRef.current = false;
    setRunning(true);
    setSteps([]);
    setAllSteps(false);
    setAnswer(null);
    if (full) setSheet(null); // watch it work; the pill shows progress
    try {
      const res = await ask(settings, {
        text: q,
        withScreen: true,
        act: true,
        history: history.current.slice(-4),
        stopped: () => stopRef.current,
        onStep: (step, done) => {
          setSteps((s) => (done ? [...s.slice(0, -1), { step, done }] : [...s, { step, done }]));
          // The picture follows the run: each finished step shows its result.
          if (done) void refresh();
        },
      });
      const said = res.captureError && !res.sawScreen ? res.captureError : res.say;
      setAnswer(said || "Done.");
      history.current.push({ q, a: res.say });
      setRequest("");
    } catch (e) {
      const msg = errText(e);
      setAnswer(
        msg === "connection closed"
          ? "The connection to the Mac dropped (phone locked or network change), so this run stopped. Ask again to carry on."
          : msg
      );
    } finally {
      setRunning(false);
      await refresh();
    }
  }

  // ---- pieces ---------------------------------------------------------------

  // Only something worth saying: what the modes do is plain from the buttons.
  const status =
    error ?? hint ?? (running ? `AI Box is working${steps.length ? ` · step ${steps.length}` : "…"}` : null);

  const viewer = (
    <Viewer
      src={shot}
      loading={loading}
      armed={mode !== "look"}
      dim={busy || running}
      offline={!!error}
      mark={mark}
      fill={full}
      onTap={onTap}
      onSize={onShotSize}
    />
  );

  const keysPanel = (
    <div className="sr-panel">
      <form
        className="sr-type"
        onSubmit={(e) => {
          e.preventDefault();
          sendText();
        }}
      >
        <input
          value={text}
          onChange={(e) => setText(e.target.value)}
          placeholder="Type on the Mac…"
          autoCapitalize="off"
          autoCorrect="off"
          enterKeyHint="send"
        />
        <button className="sr-send" disabled={!text || busy}>
          Type
        </button>
      </form>
      <div className="sr-keys">
        <button className="sr-key" onClick={() => scroll(-5)} disabled={busy}>
          Scroll ↑
        </button>
        <button className="sr-key" onClick={() => scroll(5)} disabled={busy}>
          Scroll ↓
        </button>
        {KEYS.map((k) => (
          <button key={k.combo} className="sr-key" onClick={() => void act(() => controlKey(k.combo))} disabled={busy}>
            {k.label}
          </button>
        ))}
      </div>
    </div>
  );

  const q = filter.trim().toLowerCase();
  const groups = SHORTCUTS.map((g) => ({
    ...g,
    items: q ? g.items.filter((s) => s.label.toLowerCase().includes(q) || s.keys.toLowerCase().includes(q)) : g.items,
  })).filter((g) => g.items.length);

  const shortcutsPanel = (
    <div className="sr-panel">
      <input
        className="sr-filter"
        value={filter}
        onChange={(e) => setFilter(e.target.value)}
        placeholder="Find a shortcut…"
        autoCapitalize="off"
        autoCorrect="off"
      />
      {groups.map((g) => (
        <section key={g.group} className="sr-group">
          <h4>{g.group}</h4>
          <ul>
            {g.items.map((s) => (
              <li key={s.label}>
                <button className="sr-shortcut" onClick={() => void runShortcut(s)} disabled={busy || running}>
                  <span>{s.label}</span>
                  <kbd>{s.keys}</kbd>
                </button>
              </li>
            ))}
          </ul>
        </section>
      ))}
      {groups.length === 0 && <p className="sr-muted">No shortcut matches “{filter}”.</p>}
    </div>
  );

  const shownSteps = allSteps ? steps : steps.slice(-STEPS_SHOWN);
  const askPanel = (
    <div className="sr-panel sr-ask">
      <textarea
        value={request}
        onChange={(e) => setRequest(e.target.value)}
        placeholder="e.g. Open Safari and go to gw-intech.com"
        rows={2}
        disabled={running}
      />
      <div className="sr-ask-foot">
        {steps.length > STEPS_SHOWN && (
          <button className="sr-link" type="button" onClick={() => setAllSteps((v) => !v)}>
            {allSteps ? "Show fewer steps" : `Show all ${steps.length} steps`}
          </button>
        )}
        {running ? (
          <button className="sr-send" type="button" onClick={() => (stopRef.current = true)}>
            Stop
          </button>
        ) : (
          <button className="sr-send" type="button" onClick={() => void run()} disabled={!request.trim()}>
            Go
          </button>
        )}
      </div>
      {steps.length > 0 && (
        <ol className="sr-steps" start={steps.length - shownSteps.length + 1}>
          {shownSteps.map(({ step, done }, i) => (
            <li key={steps.length - shownSteps.length + i} className={!done ? "pending" : step.ok ? "ok" : "failed"}>
              {step.message}
            </li>
          ))}
        </ol>
      )}
      {answer && (
        <div className="sr-answer">
          <Markdown>{answer}</Markdown>
        </div>
      )}
    </div>
  );

  const panels: Record<Panel, ReactElement> = { keys: keysPanel, shortcuts: shortcutsPanel, ask: askPanel };

  // ---- full screen -----------------------------------------------------------

  if (full) {
    const lastStep = steps[steps.length - 1];
    const rail = (key: Panel, label: string) => (
      <button className={sheet === key ? "sr-rb on" : "sr-rb"} onClick={() => setSheet((s) => (s === key ? null : key))}>
        {label}
      </button>
    );
    return createPortal(
      <div className="sr-full">
        <div className="sr-rail">
          <button className="sr-rb" onClick={exitFull} aria-label="Leave full screen">
            ✕
          </button>
          <div className="sr-rail-group" role="radiogroup" aria-label="What a tap does">
            {TAP_MODES.map((m) => (
              <button
                key={m.key}
                role="radio"
                aria-checked={mode === m.key}
                className={mode === m.key ? "sr-rb on" : "sr-rb"}
                onClick={() => setMode(m.key)}
              >
                {m.key === "double" ? "Dbl" : m.label}
              </button>
            ))}
          </div>
          <div className="sr-rail-group">
            <button className="sr-rb" onClick={() => scroll(-5)} disabled={busy} aria-label="Scroll up">
              ▲
            </button>
            <button className="sr-rb" onClick={() => scroll(5)} disabled={busy} aria-label="Scroll down">
              ▼
            </button>
          </div>
        </div>

        <div className="sr-full-stage">
          {viewer}
          {(running || answer || error || hint) && !sheet && (
            <div className={`sr-pill${error ? " bad" : ""}`}>
              <span className="sr-pill-text">
                {error ?? (running ? (lastStep ? lastStep.step.message : "AI Box is looking…") : (hint ?? answer))}
              </span>
              {running ? (
                <button onClick={() => (stopRef.current = true)}>Stop</button>
              ) : (
                <button
                  onClick={() => {
                    setHint(null);
                    setError(null);
                    setAnswer(null);
                  }}
                  aria-label="Dismiss"
                >
                  ✕
                </button>
              )}
            </div>
          )}
          {sheet && (
            <div className="sr-sheet">
              <div className="sr-sheet-head">
                <strong>{PANELS.find((p) => p.key === sheet)?.label}</strong>
                <button className="sr-link" onClick={() => setSheet(null)}>
                  Done
                </button>
              </div>
              {panels[sheet]}
            </div>
          )}
        </div>

        <div className="sr-rail">
          <button className="sr-rb" onClick={() => void act(missionControl)} disabled={busy} aria-label="F3, Mission Control">
            F3
          </button>
          <div className="sr-rail-group">
            {rail("keys", "Keys")}
            {rail("shortcuts", "⌘ List")}
            {rail("ask", running ? "AI ●" : "AI")}
          </div>
        </div>
      </div>,
      document.body
    );
  }

  // ---- upright ---------------------------------------------------------------

  return (
    <div className="screen-remote">
      <div className="sr-bar">
        <div className="sr-seg" role="radiogroup" aria-label="What a tap does">
          {TAP_MODES.map((m) => (
            <button
              key={m.key}
              role="radio"
              aria-checked={mode === m.key}
              className={mode === m.key ? "on" : ""}
              onClick={() => setMode(m.key)}
            >
              {m.label}
            </button>
          ))}
        </div>
        <button className="sr-chip" onClick={enterFull} aria-label="Full screen" title="Full screen">
          ⤢
        </button>
      </div>

      {status && (
        <p className={`sr-status${error ? " bad" : ""}`}>
          {status}
          {(error || hint) && (
            <button
              className="sr-x"
              onClick={() => {
                setError(null);
                setHint(null);
                if (error) void refresh();
              }}
              aria-label={error ? "Try again" : "Dismiss"}
            >
              {error ? "Retry" : "✕"}
            </button>
          )}
        </p>
      )}

      {viewer}

      <div className="sr-tabs" role="tablist">
        {PANELS.map((p) => (
          <button
            key={p.key}
            role="tab"
            aria-selected={panel === p.key}
            className={panel === p.key ? "on" : ""}
            onClick={() => setPanel(p.key)}
          >
            {p.label}
            {p.key === "ask" && running && <span className="sr-dot" />}
          </button>
        ))}
      </div>

      {panels[panel]}
    </div>
  );
}

// ---- the picture --------------------------------------------------------------

/**
 * The screenshot, zoomable. Pinch (or − / +) zooms, one finger pans when
 * zoomed, and a tap reports where it landed as a fraction of the whole screen —
 * measured on the image itself, so it stays exact at any zoom, scroll or size.
 *
 * `fill` sizes it to its parent (full screen); otherwise it is as wide as the
 * page and as tall as the Mac's aspect ratio says, and never shrinks.
 */
function Viewer({
  src,
  loading,
  armed,
  dim,
  offline,
  mark,
  fill,
  onTap,
  onSize,
}: {
  src: string | null;
  loading: boolean;
  armed: boolean;
  dim: boolean;
  offline: boolean;
  mark: { x: number; y: number } | null;
  fill: boolean;
  onTap: (fx: number, fy: number) => void;
  onSize: (w: number, h: number) => void;
}) {
  const boxRef = useRef<HTMLDivElement>(null);
  const canvasRef = useRef<HTMLDivElement>(null);
  const [box, setBox] = useState({ w: 0, h: 0 });
  const [aspect, setAspect] = useState(16 / 10);
  const [zoom, setZoom] = useState(1);
  const zoomRef = useRef(1);
  zoomRef.current = zoom;
  /** Where to scroll after a zoom: keep the point (fx, fy) under (vx, vy). */
  const anchor = useRef<{ fx: number; fy: number; vx: number; vy: number } | null>(null);
  const lastPinch = useRef(0);

  useLayoutEffect(() => {
    const el = boxRef.current;
    if (!el) return;
    const measure = () => setBox({ w: el.clientWidth, h: el.clientHeight });
    measure();
    const ro = new ResizeObserver(measure);
    ro.observe(el);
    return () => ro.disconnect();
  }, []);

  const fitW = box.w && box.h ? Math.min(box.w, box.h * aspect) : box.w;
  const cw = fitW * zoom;
  const ch = (fitW / aspect) * zoom;

  useLayoutEffect(() => {
    const el = boxRef.current;
    const a = anchor.current;
    if (!el || !a) return;
    anchor.current = null;
    el.scrollLeft = a.fx * cw - a.vx;
    el.scrollTop = a.fy * ch - a.vy;
  }, [cw, ch]);

  /** Zoom to `z`, keeping the picture point under viewport point (vx, vy) still. */
  const zoomTo = useCallback((z: number, vx?: number, vy?: number) => {
    const el = boxRef.current;
    const canvas = canvasRef.current;
    if (!el || !canvas) return;
    const nz = clamp(z, 1, MAX_ZOOM);
    if (nz === zoomRef.current) return;
    const br = el.getBoundingClientRect();
    const cr = canvas.getBoundingClientRect();
    const px = vx ?? br.width / 2;
    const py = vy ?? br.height / 2;
    anchor.current = {
      fx: clamp((br.left + px - cr.left) / cr.width, 0, 1),
      fy: clamp((br.top + py - cr.top) / cr.height, 0, 1),
      vx: px,
      vy: py,
    };
    setZoom(nz);
  }, []);

  // Pinch, by hand: the page itself must not zoom (that throws every tap off),
  // and iOS ignores user-scalable, so the gesture is taken here instead.
  useEffect(() => {
    const el = boxRef.current;
    if (!el) return;
    let start: { d: number; z: number } | null = null;
    const dist = (t: TouchList) => Math.hypot(t[0].clientX - t[1].clientX, t[0].clientY - t[1].clientY);
    const mid = (t: TouchList) => {
      const r = el.getBoundingClientRect();
      return { x: (t[0].clientX + t[1].clientX) / 2 - r.left, y: (t[0].clientY + t[1].clientY) / 2 - r.top };
    };
    const onStart = (e: TouchEvent) => {
      if (e.touches.length === 2) {
        start = { d: dist(e.touches), z: zoomRef.current };
        lastPinch.current = Date.now();
      }
    };
    const onMove = (e: TouchEvent) => {
      if (!start || e.touches.length !== 2) return;
      e.preventDefault();
      const m = mid(e.touches);
      zoomTo((start.z * dist(e.touches)) / start.d, m.x, m.y);
      lastPinch.current = Date.now();
    };
    const onEnd = (e: TouchEvent) => {
      if (e.touches.length < 2) start = null;
    };
    const noGesture = (e: Event) => e.preventDefault(); // Safari's own pinch
    el.addEventListener("touchstart", onStart, { passive: true });
    el.addEventListener("touchmove", onMove, { passive: false });
    el.addEventListener("touchend", onEnd);
    el.addEventListener("touchcancel", onEnd);
    el.addEventListener("gesturestart", noGesture);
    el.addEventListener("gesturechange", noGesture);
    return () => {
      el.removeEventListener("touchstart", onStart);
      el.removeEventListener("touchmove", onMove);
      el.removeEventListener("touchend", onEnd);
      el.removeEventListener("touchcancel", onEnd);
      el.removeEventListener("gesturestart", noGesture);
      el.removeEventListener("gesturechange", noGesture);
    };
  }, [zoomTo]);

  function onClick(e: React.MouseEvent<HTMLImageElement>) {
    if (Date.now() - lastPinch.current < 400) return; // the end of a pinch
    const r = e.currentTarget.getBoundingClientRect();
    if (!r.width || !r.height) return;
    onTap(clamp((e.clientX - r.left) / r.width, 0, 1), clamp((e.clientY - r.top) / r.height, 0, 1));
  }

  return (
    <div
      className={`sr-viewer${fill ? " fill" : ""}${armed ? " armed" : ""}${dim ? " busy" : ""}`}
      style={fill ? undefined : { aspectRatio: String(aspect) }}
    >
      <div className="sr-scroll" ref={boxRef}>
        {src ? (
          <div className="sr-canvas" ref={canvasRef} style={{ width: cw, height: ch }}>
            <img
              src={src}
              alt="Your Mac's screen"
              onClick={onClick}
              draggable={false}
              onLoad={(e) => {
                const { naturalWidth: w, naturalHeight: h } = e.currentTarget;
                if (w && h) {
                  setAspect(w / h);
                  onSize(w, h);
                }
              }}
            />
            {mark && <span className="sr-mark" style={{ left: `${mark.x * 100}%`, top: `${mark.y * 100}%` }} />}
          </div>
        ) : (
          <div className="sr-empty">{loading ? "Looking at your Mac…" : "No screenshot yet."}</div>
        )}
      </div>
      {src && <span className={`sr-live${offline ? " off" : ""}`} title={offline ? "Not updating" : "Live"} />}
      {src && (
        <div className="sr-zoom">
          <button onClick={() => zoomTo(zoomRef.current - 1)} disabled={zoom <= 1} aria-label="Zoom out">
            −
          </button>
          <button onClick={() => zoomTo(1)} aria-label="Fit">
            {zoom <= 1 ? "1×" : `${zoom.toFixed(zoom < 2 ? 1 : 0)}×`}
          </button>
          <button onClick={() => zoomTo(Math.floor(zoomRef.current) + 1)} disabled={zoom >= MAX_ZOOM} aria-label="Zoom in">
            +
          </button>
        </div>
      )}
    </div>
  );
}

// The Mac's screen, on the phone.
//
// Two ways to use it, on one page:
//   * by hand — a screenshot of the Mac you can refresh (or keep live), tap to
//     click where you tapped, type into whatever has focus, press keys, scroll;
//   * by asking — "open Mail and archive the top three": Screen Assist runs on
//     the Mac exactly as it does from the hotkey, and the screenshot here
//     follows it step by step.
//
// Only offered over the companion server: on the Mac itself, this would be a
// picture of the window you are already looking at.
import { useCallback, useEffect, useRef, useState } from "react";
import { captureScreen, controlClick, controlKey, controlScroll, controlType, screenSize } from "../lib/api";
import { ask } from "../lib/screenAssist";
import Markdown from "./Markdown";
import type { Step } from "../lib/control";
import type { Settings } from "../lib/settings";

type TapMode = "look" | "click" | "double" | "right";

const TAP_MODES: { key: TapMode; label: string }[] = [
  { key: "look", label: "Look" },
  { key: "click", label: "Click" },
  { key: "double", label: "Double" },
  { key: "right", label: "Right" },
];

const KEYS: { combo: string; label: string }[] = [
  { combo: "return", label: "Return" },
  { combo: "escape", label: "Esc" },
  { combo: "tab", label: "Tab" },
  { combo: "delete", label: "⌫" },
  { combo: "cmd+space", label: "⌘ Space" },
  { combo: "cmd+tab", label: "⌘ Tab" },
];

/** How often Live refreshes the screenshot. */
const LIVE_MS = 2500;
/** How long after an action before looking again, so the Mac has reacted. */
const SETTLE_MS = 600;

const wait = (ms: number) => new Promise((r) => setTimeout(r, ms));

export default function ScreenRemote({ settings }: { settings: Settings }) {
  const [shot, setShot] = useState<string | null>(null);
  const [shotAt, setShotAt] = useState<Date | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const [live, setLive] = useState(false);
  const [mode, setMode] = useState<TapMode>("look");
  const [mark, setMark] = useState<{ x: number; y: number } | null>(null);
  const [text, setText] = useState("");
  const [busy, setBusy] = useState(false);
  const lastPoint = useRef<{ x: number; y: number } | null>(null);
  const size = useRef<[number, number] | null>(null);

  // Asking
  const [request, setRequest] = useState("");
  const [running, setRunning] = useState(false);
  const [steps, setSteps] = useState<{ step: Step; done: boolean }[]>([]);
  const [answer, setAnswer] = useState<string | null>(null);
  const stopRef = useRef(false);
  const history = useRef<{ q: string; a: string }[]>([]);

  // One capture at a time: Live, a tap and the agent can all want a new
  // picture at once, and the Mac only needs to take one.
  const inFlight = useRef<Promise<void> | null>(null);
  const refresh = useCallback((): Promise<void> => {
    if (inFlight.current) return inFlight.current;
    setLoading(true);
    const p = captureScreen()
      .then((b64) => {
        setShot(`data:image/jpeg;base64,${b64}`);
        setShotAt(new Date());
        setError(null);
      })
      .catch((e) => {
        setError(String(e).replace(/^Error:\s*/, ""));
        setLive(false);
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

  useEffect(() => {
    if (!live) return;
    const t = setInterval(() => void refresh(), LIVE_MS);
    return () => clearInterval(t);
  }, [live, refresh]);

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
      setError(String(e).replace(/^Error:\s*/, ""));
    } finally {
      setBusy(false);
    }
  }

  function onTap(e: React.MouseEvent<HTMLImageElement>) {
    if (mode === "look" || busy || running) return;
    const r = e.currentTarget.getBoundingClientRect();
    const fx = (e.clientX - r.left) / r.width;
    const fy = (e.clientY - r.top) / r.height;
    setMark({ x: fx, y: fy });
    setTimeout(() => setMark(null), 900);
    void act(async () => {
      const p = await points(fx, fy);
      lastPoint.current = p;
      await controlClick(p.x, p.y, mode === "right" ? "right" : "left", mode === "double" ? 2 : 1);
    });
  }

  async function scroll(dy: number) {
    await act(async () => {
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

  async function run() {
    const q = request.trim();
    if (!q || running) return;
    stopRef.current = false;
    setRunning(true);
    setSteps([]);
    setAnswer(null);
    setLive(false);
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
      setAnswer(String(e).replace(/^Error:\s*/, ""));
    } finally {
      setRunning(false);
      await refresh();
    }
  }

  return (
    <div className="screen-remote">
      <div className="sr-bar">
        <div className="sr-modes" role="radiogroup" aria-label="What a tap does">
          {TAP_MODES.map((m) => (
            <button
              key={m.key}
              role="radio"
              aria-checked={mode === m.key}
              className={mode === m.key ? "sr-chip on" : "sr-chip"}
              onClick={() => setMode(m.key)}
            >
              {m.label}
            </button>
          ))}
        </div>
        <div className="sr-actions">
          <button className={live ? "sr-chip on" : "sr-chip"} onClick={() => setLive((v) => !v)}>
            {live ? "● Live" : "Live"}
          </button>
          <button className="sr-chip" onClick={() => void refresh()} disabled={loading}>
            {loading ? "…" : "↻"}
          </button>
        </div>
      </div>

      <p className="sr-status">
        {error
          ? error
          : mode === "look"
            ? "Tap Click to use the Mac from here."
            : `Tap the screenshot to ${mode === "double" ? "double-click" : mode === "right" ? "right-click" : "click"} there.`}
        {shotAt && !error && <span> · {shotAt.toLocaleTimeString()}</span>}
      </p>

      <div className={`sr-shot${mode !== "look" ? " armed" : ""}${busy || running ? " busy" : ""}`}>
        {shot ? (
          <img src={shot} alt="Your Mac's screen" onClick={onTap} draggable={false} />
        ) : (
          <div className="sr-empty">{loading ? "Looking at your Mac…" : "No screenshot yet."}</div>
        )}
        {mark && <span className="sr-mark" style={{ left: `${mark.x * 100}%`, top: `${mark.y * 100}%` }} />}
      </div>

      <div className="sr-row">
        <button className="sr-chip" onClick={() => void scroll(-5)} disabled={busy}>
          Scroll ↑
        </button>
        <button className="sr-chip" onClick={() => void scroll(5)} disabled={busy}>
          Scroll ↓
        </button>
        {KEYS.map((k) => (
          <button key={k.combo} className="sr-chip" onClick={() => void act(() => controlKey(k.combo))} disabled={busy}>
            {k.label}
          </button>
        ))}
      </div>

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
        />
        <button className="sr-send" disabled={!text || busy}>
          Type
        </button>
      </form>

      <section className="sr-ask">
        <h3>Ask AI Box to do it</h3>
        <textarea
          value={request}
          onChange={(e) => setRequest(e.target.value)}
          placeholder="e.g. Open Safari and go to gw-intech.com"
          rows={2}
          disabled={running}
        />
        <div className="sr-ask-foot">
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
          <ol className="sr-steps">
            {steps.map(({ step, done }, i) => (
              <li key={i} className={!done ? "pending" : step.ok ? "ok" : "failed"}>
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
      </section>
    </div>
  );
}

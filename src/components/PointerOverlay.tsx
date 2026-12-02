import { useCallback, useEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import {
  AnimatePresence,
  MotionConfig,
  animate,
  motion,
  useMotionValue,
  useReducedMotion,
  type AnimationPlaybackControls,
} from "framer-motion";
import { z } from "zod";
import { PointerCuePayloadSchema, type PointerCuePayload } from "../types";
import { useTaskUiStore } from "../store";

const IS_DEV =
  typeof window !== "undefined" &&
  window.location.hostname === "localhost" &&
  window.location.port === "1420";

const PointerThinkingSchema = z.object({ label: z.string() });

/** Auto-hide if the engine goes quiet while the cursor is parked (crash, lost event). */
const IDLE_SAFETY_MS = 45_000;

type Point = { x: number; y: number };
type Mode = "hidden" | "thinking" | "cue" | "parked";
type Tone = "primary" | "success" | "error" | "warning";

/**
 * Same eased quadratic-bezier arc as `GlidePath` in `src-tauri/src/automation.rs`,
 * so the drawn agent cursor and the real macOS cursor travel together.
 */
function glidePath(start: Point, end: Point) {
  const dx = end.x - start.x;
  const dy = end.y - start.y;
  const distance = Math.hypot(dx, dy);
  const mx = (start.x + end.x) / 2;
  const my = (start.y + end.y) / 2;
  const bend = Math.min(distance * 0.16, 90);
  const control =
    distance > 0
      ? { x: mx + (-dy / distance) * bend, y: my + (dx / distance) * bend }
      : { x: mx, y: my };
  const durationMs = distance < 4 ? 0 : Math.min(480, Math.max(220, 180 + distance * 0.22));
  const pointAt = (t: number): Point => {
    const e = t < 0.5 ? 4 * t * t * t : 1 - Math.pow(-2 * t + 2, 3) / 2;
    const u = 1 - e;
    return {
      x: u * u * start.x + 2 * u * e * control.x + e * e * end.x,
      y: u * u * start.y + 2 * u * e * control.y + e * e * end.y,
    };
  };
  const svg = `M ${start.x} ${start.y} Q ${control.x} ${control.y} ${end.x} ${end.y}`;
  return { durationMs, pointAt, svg };
}

function toneFor(badge: string): Tone {
  switch (badge) {
    case "Done":
      return "success";
    case "Blocked":
    case "Loop Stopped":
      return "error";
    case "Recovering":
      return "warning";
    default:
      return "primary";
  }
}

function verbFor(badge: string): string {
  switch (badge) {
    case "Click":
      return "Clicking";
    case "Double-Click":
      return "Double-clicking";
    case "Right-Click":
      return "Right-clicking";
    case "Drag":
      return "Dragging";
    case "Type":
      return "Typing";
    case "Paste":
      return "Pasting";
    case "Shortcut":
      return "Pressing keys";
    case "Scroll":
      return "Scrolling";
    case "Open App":
      return "Opening app";
    case "Focus App":
      return "Switching app";
    case "Open URL":
      return "Opening link";
    case "Open Path":
      return "Opening file";
    case "Wait":
      return "Waiting";
    case "Clipboard":
      return "Reading clipboard";
    default:
      return badge;
  }
}

const TONE_RGB: Record<Tone, string> = {
  primary: "var(--color-primary)",
  success: "var(--color-success)",
  error: "var(--color-error)",
  warning: "var(--color-warning)",
};

export function PointerOverlay() {
  const setActiveCue = useTaskUiStore((s) => s.setActiveCue);
  const reduceMotion = useReducedMotion() ?? false;

  const [mode, setMode] = useState<Mode>("hidden");
  const [visible, setVisible] = useState(true);
  const [cue, setCue] = useState<PointerCuePayload | null>(null);
  const [thinkingLabel, setThinkingLabel] = useState("Thinking");
  const [hasCursor, setHasCursor] = useState(false);
  const [arrived, setArrived] = useState(false);
  const [trail, setTrail] = useState<{ key: string; d: string; ms: number } | null>(null);
  const [cursorPos, setCursorPos] = useState<Point>({ x: 0, y: 0 });

  const cx = useMotionValue(0);
  const cy = useMotionValue(0);
  const posRef = useRef<Point | null>(null);
  const travelRef = useRef<AnimationPlaybackControls | null>(null);
  const dismissTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const idleTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const sessionEnded = useRef(false);
  const modeRef = useRef<Mode>("hidden");
  modeRef.current = mode;

  const placeCursor = useCallback(
    (p: Point) => {
      travelRef.current?.stop();
      posRef.current = p;
      cx.set(p.x);
      cy.set(p.y);
      setCursorPos(p);
      setHasCursor(true);
    },
    [cx, cy],
  );

  const hideAll = useCallback(() => {
    travelRef.current?.stop();
    posRef.current = null;
    setHasCursor(false);
    setCue(null);
    setActiveCue(null);
    setTrail(null);
    setMode("hidden");
  }, [setActiveCue]);

  const armIdleSafety = useCallback(() => {
    if (idleTimer.current) clearTimeout(idleTimer.current);
    idleTimer.current = setTimeout(hideAll, IDLE_SAFETY_MS);
  }, [hideAll]);

  const travelTo = useCallback(
    (target: Point, id: string) => {
      const from = posRef.current;
      travelRef.current?.stop();
      setArrived(false);

      if (!from || reduceMotion) {
        // First appearance: drop in right at the target rather than flying across the screen.
        placeCursor(target);
        setTrail(null);
        setArrived(true);
        return;
      }

      const path = glidePath(from, target);
      if (path.durationMs === 0) {
        placeCursor(target);
        setArrived(true);
        return;
      }
      // Lead the real cursor slightly; the engine starts its glide ~50ms after emitting.
      const ms = path.durationMs + 60;
      setTrail({ key: id, d: path.svg, ms });
      setHasCursor(true);
      posRef.current = target;
      setCursorPos(target);
      travelRef.current = animate(0, 1, {
        duration: ms / 1000,
        ease: "linear",
        onUpdate: (t) => {
          const p = path.pointAt(t);
          cx.set(p.x);
          cy.set(p.y);
        },
        onComplete: () => setArrived(true),
      });
    },
    [cx, cy, placeCursor, reduceMotion],
  );

  useEffect(() => {
    const win = getCurrentWindow();
    void win.setIgnoreCursorEvents(true).catch(() => undefined);

    let mounted = true;
    const unlisteners: Array<() => void> = [];
    const track = (p: Promise<() => void>, name: string) => {
      p.then((un) => (mounted ? unlisteners.push(un) : un())).catch((err: unknown) => {
        if (IS_DEV) console.warn(`Failed to listen for ${name}`, err);
      });
    };
    const clearDismiss = () => {
      if (dismissTimer.current) {
        clearTimeout(dismissTimer.current);
        dismissTimer.current = null;
      }
    };

    track(
      listen<unknown>("pointer-cue", (event) => {
        if (!mounted) return;
        void win.setIgnoreCursorEvents(true).catch(() => undefined);
        const parsed = PointerCuePayloadSchema.safeParse(event.payload);
        if (!parsed.success) {
          if (IS_DEV) console.warn("Invalid pointer-cue payload", parsed.error);
          return;
        }
        const next = parsed.data;
        sessionEnded.current = false;
        clearDismiss();
        armIdleSafety();
        setVisible(true);
        setCue(next);
        setActiveCue(next);
        setMode("cue");

        if (next.showPointer) {
          travelTo({ x: next.targetX, y: next.targetY }, next.id);
        } else {
          setArrived(true);
          setTrail(null);
        }

        dismissTimer.current = setTimeout(() => {
          if (!mounted) return;
          setCue(null);
          setActiveCue(null);
          if (sessionEnded.current || !posRef.current) {
            hideAll();
          } else {
            setMode("parked");
          }
        }, next.dismissAfterMs);
      }),
      "pointer-cue",
    );

    track(
      listen<unknown>("pointer-thinking", (event) => {
        if (!mounted) return;
        const parsed = PointerThinkingSchema.safeParse(event.payload);
        sessionEnded.current = false;
        clearDismiss();
        armIdleSafety();
        setThinkingLabel(parsed.success ? parsed.data.label : "Thinking");
        setCue(null);
        setActiveCue(null);
        setTrail(null);
        if (!posRef.current) {
          placeCursor({ x: window.innerWidth * 0.5, y: window.innerHeight * 0.42 });
        }
        setArrived(true);
        setVisible(true);
        setMode("thinking");
      }),
      "pointer-thinking",
    );

    // The engine clears right before it screenshots: vanish instantly (no fade frames to
    // capture) but remember where the cursor was so the next move glides from there.
    track(
      listen<unknown>("clear-pointer-cue", () => {
        if (!mounted) return;
        clearDismiss();
        setVisible(false);
        setTrail(null);
      }),
      "clear-pointer-cue",
    );

    track(
      listen<unknown>("pointer-session-end", () => {
        if (!mounted) return;
        sessionEnded.current = true;
        if (modeRef.current !== "cue") hideAll();
      }),
      "pointer-session-end",
    );

    return () => {
      mounted = false;
      clearDismiss();
      if (idleTimer.current) clearTimeout(idleTimer.current);
      travelRef.current?.stop();
      unlisteners.forEach((un) => un());
    };
  }, [armIdleSafety, hideAll, placeCursor, setActiveCue, travelTo]);

  const pointerCue = cue?.showPointer ? cue : null;
  const tone: Tone = cue ? toneFor(cue.actionBadge) : "primary";
  const toneRgb = TONE_RGB[tone];
  const showCursor = hasCursor && mode !== "hidden";
  const isThinking = mode === "thinking";

  const chipText = isThinking
    ? thinkingLabel
    : cue
      ? verbFor(cue.actionBadge)
      : "Working";

  // Keep the label + bubble on-screen near edges.
  const vw = typeof window !== "undefined" ? window.innerWidth : 1440;
  const vh = typeof window !== "undefined" ? window.innerHeight : 900;
  const flipX = cursorPos.x > vw - 320;
  const flipY = cursorPos.y > vh - 170;

  const boxW = pointerCue?.targetWidth != null ? Math.max(18, pointerCue.targetWidth) : null;
  const boxH = pointerCue?.targetHeight != null ? Math.max(18, pointerCue.targetHeight) : null;

  return (
    <MotionConfig reducedMotion="user">
      <main aria-live="polite" className="overlay-canvas">
        <div
          className="fixed inset-0 pointer-events-none"
          style={{ opacity: visible ? 1 : 0, transition: "none" }}
        >
          {/* Comet trail of the last glide */}
          <AnimatePresence>
            {trail && !reduceMotion ? (
              <motion.svg
                key={trail.key}
                className="fixed inset-0 h-full w-full overflow-visible"
                initial={{ opacity: 1 }}
                animate={{ opacity: 0 }}
                exit={{ opacity: 0 }}
                transition={{ delay: trail.ms / 1000, duration: 0.45 }}
                aria-hidden="true"
              >
                <path
                  d={trail.d}
                  pathLength={1}
                  fill="none"
                  stroke="rgb(var(--color-primary))"
                  strokeOpacity={0.45}
                  strokeWidth={2.5}
                  strokeLinecap="round"
                  style={{
                    strokeDasharray: 1,
                    strokeDashoffset: 1,
                    animation: `agent-trail-draw ${trail.ms}ms cubic-bezier(0.65, 0, 0.35, 1) forwards`,
                  }}
                />
              </motion.svg>
            ) : null}
          </AnimatePresence>

          {/* Target lock: corner brackets that snap onto the element */}
          <AnimatePresence>
            {pointerCue && mode === "cue" ? (
              <TargetLock
                key={pointerCue.id}
                x={pointerCue.targetX}
                y={pointerCue.targetY}
                width={boxW}
                height={boxH}
                locked={arrived}
                acting={pointerCue.isActing}
                ocrId={pointerCue.targetOcrId}
              />
            ) : null}
          </AnimatePresence>

          {/* Agent cursor + live status */}
          <AnimatePresence>
            {showCursor ? (
              <motion.div
                key="agent-cursor"
                className="fixed left-0 top-0"
                style={{ x: cx, y: cy }}
                initial={{ opacity: 0 }}
                animate={{ opacity: 1 }}
                exit={{ opacity: 0, transition: { duration: 0.25 } }}
              >
                <motion.div
                  initial={{ scale: 0.4, rotate: -20 }}
                  animate={{ scale: 1, rotate: 0 }}
                  transition={{ type: "spring", stiffness: 520, damping: 26 }}
                  style={{ originX: 0, originY: 0 }}
                >
                  <AgentCursor thinking={isThinking} toneRgb={toneRgb} />
                </motion.div>

                <div
                  className="absolute"
                  style={{
                    left: flipX ? undefined : 22,
                    right: flipX ? 10 : undefined,
                    top: flipY ? undefined : 24,
                    bottom: flipY ? 6 : undefined,
                  }}
                >
                  <div className={`flex flex-col gap-1.5 ${flipX ? "items-end" : "items-start"}`}>
                    {flipY ? (
                      <Bubble cue={cue} toneRgb={toneRgb} flipX={flipX} />
                    ) : null}
                    <StatusChip
                      text={chipText}
                      thinking={isThinking}
                      toneRgb={toneRgb}
                      step={cue?.stepNumber ?? null}
                    />
                    {!flipY ? <Bubble cue={cue} toneRgb={toneRgb} flipX={flipX} /> : null}
                  </div>
                </div>
              </motion.div>
            ) : null}
          </AnimatePresence>

          {/* Status-only message before the cursor has a position (e.g. first step is a shortcut) */}
          <AnimatePresence>
            {cue && !showCursor && mode === "cue" ? (
              <motion.div
                key={cue.id}
                className="fixed left-0 top-0"
                initial={{ opacity: 0, y: cue.targetY - 10, x: cue.targetX }}
                animate={{ opacity: 1, y: cue.targetY, x: cue.targetX }}
                exit={{ opacity: 0, y: cue.targetY - 6 }}
                transition={{ type: "spring", stiffness: 420, damping: 32 }}
              >
                <div className="-translate-x-1/2 flex flex-col items-center gap-1.5">
                  <StatusChip text={verbFor(cue.actionBadge)} thinking={false} toneRgb={toneRgb} step={cue.stepNumber} />
                  <Bubble cue={cue} toneRgb={toneRgb} flipX={false} />
                </div>
              </motion.div>
            ) : null}
          </AnimatePresence>
        </div>
      </main>
    </MotionConfig>
  );
}

function AgentCursor({ thinking, toneRgb }: { thinking: boolean; toneRgb: string }) {
  const color = `rgb(${toneRgb})`;
  return (
    <div className="relative" style={{ width: 26, height: 30 }}>
      {/* soft glow under the tip */}
      <span
        className="absolute -left-4 -top-4 h-8 w-8 rounded-full blur-md"
        style={{ background: `rgb(${toneRgb} / 0.45)` }}
      />
      {thinking ? (
        <motion.span
          className="absolute -left-[13px] -top-[13px] h-[26px] w-[26px] rounded-full"
          style={{
            background: `conic-gradient(from 0deg, transparent 0deg, ${color} 120deg, transparent 240deg)`,
            WebkitMask: "radial-gradient(circle, transparent 9px, #000 10px)",
            mask: "radial-gradient(circle, transparent 9px, #000 10px)",
          }}
          animate={{ rotate: 360 }}
          transition={{ duration: 1.1, repeat: Infinity, ease: "linear" }}
        />
      ) : null}
      <motion.svg
        width="26"
        height="30"
        viewBox="0 0 26 30"
        aria-hidden="true"
        className="relative"
        style={{ filter: `drop-shadow(0 2px 6px rgb(0 0 0 / 0.35)) drop-shadow(0 0 8px rgb(${toneRgb} / 0.6))` }}
        animate={thinking ? { y: [0, -2, 0] } : { y: 0 }}
        transition={thinking ? { duration: 1.6, repeat: Infinity, ease: "easeInOut" } : { duration: 0.2 }}
      >
        <defs>
          <linearGradient id="agent-cursor-fill" x1="0" y1="0" x2="1" y2="1">
            <stop offset="0" stopColor={color} />
            <stop offset="1" stopColor="#8b5cf6" />
          </linearGradient>
        </defs>
        <path
          d="M2 1.5 L2 24.5 L8.2 18.6 L12.4 28 L16.6 26.1 L12.5 16.9 L21 16.9 Z"
          fill="url(#agent-cursor-fill)"
          stroke="white"
          strokeWidth="1.8"
          strokeLinejoin="round"
        />
      </motion.svg>
    </div>
  );
}

function StatusChip({
  text,
  thinking,
  toneRgb,
  step,
}: {
  text: string;
  thinking: boolean;
  toneRgb: string;
  step: number | null;
}) {
  return (
    <motion.div
      layout
      className="agent-chip"
      style={{
        background: `linear-gradient(135deg, rgb(${toneRgb}), #8b5cf6)`,
        boxShadow: `0 6px 20px -6px rgb(${toneRgb} / 0.7)`,
      }}
      transition={{ type: "spring", stiffness: 500, damping: 34 }}
    >
      <SparkIcon spinning={thinking} />
      <AnimatePresence mode="popLayout" initial={false}>
        <motion.span
          key={text}
          initial={{ opacity: 0, y: 6 }}
          animate={{ opacity: 1, y: 0 }}
          exit={{ opacity: 0, y: -6 }}
          transition={{ duration: 0.16 }}
          className="agent-chip-text"
        >
          {text}
          {thinking ? <ThinkingDots /> : null}
        </motion.span>
      </AnimatePresence>
      {step !== null && !thinking ? (
        <span className="ml-0.5 rounded-full bg-[rgb(255_255_255/0.2)] px-1.5 text-[10px] font-semibold tabular-nums">
          {step}
        </span>
      ) : null}
      <span className="agent-chip-shimmer" aria-hidden="true" />
    </motion.div>
  );
}

function Bubble({
  cue,
  toneRgb,
  flipX,
}: {
  cue: PointerCuePayload | null;
  toneRgb: string;
  flipX: boolean;
}) {
  return (
    <AnimatePresence mode="wait" initial={false}>
      {cue && cue.message.trim() ? (
        <motion.div
          key={cue.id}
          initial={{ opacity: 0, y: -4, scale: 0.96 }}
          animate={{ opacity: 1, y: 0, scale: 1 }}
          exit={{ opacity: 0, scale: 0.96, transition: { duration: 0.12 } }}
          transition={{ type: "spring", stiffness: 420, damping: 30, delay: 0.05 }}
          className="agent-bubble"
          style={{
            borderColor: `rgb(${toneRgb} / 0.35)`,
            transformOrigin: flipX ? "top right" : "top left",
          }}
        >
          {cue.message}
        </motion.div>
      ) : null}
    </AnimatePresence>
  );
}

function TargetLock({
  x,
  y,
  width,
  height,
  locked,
  acting,
  ocrId,
}: {
  x: number;
  y: number;
  width: number | null;
  height: number | null;
  locked: boolean;
  acting: boolean;
  ocrId: number | null;
}) {
  const pad = 6;
  const w = (width ?? 30) + pad * 2;
  const h = (height ?? 30) + pad * 2;
  const arm = Math.max(7, Math.min(14, Math.min(w, h) * 0.3));
  const corner = "absolute border-[rgb(var(--color-primary))]";

  return (
    <motion.div
      className="fixed left-0 top-0"
      style={{ x: x - w / 2, y: y - h / 2, width: w, height: h }}
      initial={{ opacity: 0, scale: 1.35 }}
      animate={locked ? { opacity: 1, scale: 1 } : { opacity: 0.5, scale: 1.2 }}
      exit={{ opacity: 0, scale: 0.9, transition: { duration: 0.15 } }}
      transition={{ type: "spring", stiffness: 420, damping: 24 }}
    >
      {/* soft wash so the target reads as "selected" without hiding it */}
      <motion.div
        className="absolute inset-0 rounded-[10px]"
        style={{
          background: "rgb(var(--color-primary) / 0.08)",
          boxShadow: "0 0 0 1px rgb(var(--color-primary) / 0.18), 0 0 24px rgb(var(--color-primary) / 0.25)",
        }}
        animate={locked && acting ? { opacity: [0.6, 1, 0.6] } : { opacity: 0.8 }}
        transition={locked && acting ? { duration: 1.4, repeat: Infinity, ease: "easeInOut" } : undefined}
      />
      <span className={`${corner} left-0 top-0 rounded-tl-[8px] border-l-2 border-t-2`} style={{ width: arm, height: arm }} />
      <span className={`${corner} right-0 top-0 rounded-tr-[8px] border-r-2 border-t-2`} style={{ width: arm, height: arm }} />
      <span className={`${corner} bottom-0 left-0 rounded-bl-[8px] border-b-2 border-l-2`} style={{ width: arm, height: arm }} />
      <span className={`${corner} bottom-0 right-0 rounded-br-[8px] border-b-2 border-r-2`} style={{ width: arm, height: arm }} />

      {/* one scan sweep as the lock lands */}
      {locked ? (
        <motion.span
          className="absolute inset-x-1 h-[2px] rounded-full"
          style={{ background: "linear-gradient(90deg, transparent, rgb(var(--color-primary)), transparent)" }}
          initial={{ top: 2, opacity: 0.9 }}
          animate={{ top: h - 4, opacity: 0 }}
          transition={{ duration: 0.45, ease: "easeOut" }}
        />
      ) : null}

      {/* click ripple at the exact point */}
      {locked && acting ? (
        <>
          {[0, 0.18].map((delay) => (
            <motion.span
              key={delay}
              className="absolute rounded-full border-2 border-[rgb(var(--color-primary))]"
              style={{ left: w / 2 - 10, top: h / 2 - 10, width: 20, height: 20 }}
              initial={{ scale: 0.3, opacity: 0.9 }}
              animate={{ scale: 2.6, opacity: 0 }}
              transition={{ duration: 0.6, delay: 0.08 + delay, ease: "easeOut" }}
            />
          ))}
        </>
      ) : null}

      {ocrId !== null ? (
        <span className="absolute -top-5 left-0 rounded-md bg-[rgb(var(--color-primary))] px-1.5 py-px font-mono text-[9px] font-bold text-[#fff] shadow">
          #{ocrId}
        </span>
      ) : null}
    </motion.div>
  );
}

function SparkIcon({ spinning }: { spinning: boolean }) {
  return (
    <motion.svg
      width="12"
      height="12"
      viewBox="0 0 24 24"
      aria-hidden="true"
      animate={spinning ? { rotate: 360, scale: [1, 1.15, 1] } : { rotate: 0, scale: 1 }}
      transition={spinning ? { duration: 2, repeat: Infinity, ease: "linear" } : { duration: 0.2 }}
    >
      <path
        d="M12 1.5c.6 4.9 3.6 7.9 10.5 10.5-6.9 2.6-9.9 5.6-10.5 10.5C11.4 17.6 8.4 14.6 1.5 12 8.4 9.4 11.4 6.4 12 1.5Z"
        fill="white"
      />
    </motion.svg>
  );
}

function ThinkingDots() {
  return (
    <span className="ml-0.5 inline-flex gap-[2px]" aria-hidden="true">
      {[0, 1, 2].map((i) => (
        <motion.span
          key={i}
          className="inline-block h-[3px] w-[3px] rounded-full bg-[#fff]"
          animate={{ opacity: [0.25, 1, 0.25], y: [0, -2, 0] }}
          transition={{ duration: 0.9, repeat: Infinity, delay: i * 0.15 }}
        />
      ))}
    </span>
  );
}

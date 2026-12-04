import { useEffect, useRef } from "react";
import { events, type VoiceState } from "../lib/api";
import { useEvent } from "../lib/hooks";

const SIZE = 160;
const CENTER = SIZE / 2;
const BAR_WIDTH = 10;
const BAR_GAP = 8;
const MAX_HEIGHT = 84;

/** Relative height of each bar: short at the edges, tallest in the middle. */
const PROFILE = [0.18, 0.45, 0.78, 1, 0.78, 0.45, 0.18];

const COLORS: Record<VoiceState, string> = {
  off: "--orb-idle",
  listening: "--orb-listening",
  processing: "--accent",
  responding: "--orb-speaking",
};

type Rgb = [number, number, number];

/** Rounded bars that rise with the microphone while listening, ripple while thinking, and
 * follow Luna's voice while she speaks. Only loudness reaches the window, never audio. */
export function VoiceOrb({ state }: { state: VoiceState }) {
  const canvas = useRef<HTMLCanvasElement>(null);
  const level = useRef(0);
  const current = useRef(state);
  const wake = useRef<() => void>(() => {});

  useEvent(() =>
    events.onVoiceLevel((value) => {
      level.current = Math.max(level.current, value);
      wake.current();
    }),
  );

  useEffect(() => {
    current.current = state;
    wake.current();
  }, [state]);

  useEffect(() => {
    const element = canvas.current;
    const context = element?.getContext("2d");
    if (!element || !context) return;
    const ratio = window.devicePixelRatio || 1;
    element.width = SIZE * ratio;
    element.height = SIZE * ratio;
    context.setTransform(ratio, 0, 0, ratio, 0, 0);
    const styles = getComputedStyle(element);
    const colorOf = (state: VoiceState) =>
      parseColor(styles.getPropertyValue(COLORS[state]));
    const reduced =
      window.matchMedia?.("(prefers-reduced-motion: reduce)").matches ?? false;

    const heights = PROFILE.map(() => BAR_WIDTH);
    let color = colorOf(current.current);
    let glow = 0;
    let energy = 0;
    let clock = 0;
    let last = performance.now();
    let frame = 0;
    let running = false;

    const step = (now: number) => {
      const elapsed = Math.min((now - last) / 1000, 0.1);
      last = now;
      const state = current.current;
      const heard =
        state === "listening" || state === "responding" ? level.current : 0;
      // Rises quickly to a peak and settles slowly, like a level meter.
      energy += (heard - energy) * (heard > energy ? 0.35 : 0.08);
      level.current *= 0.9;
      const moving = state !== "off" && !reduced;
      if (moving) clock += elapsed;

      const ease = reduced ? 1 : 1 - Math.exp(-elapsed * 10);
      const colorEase = reduced ? 1 : 1 - Math.exp(-elapsed * 5);
      let settled = true;
      heights.forEach((height, index) => {
        const target = targetHeight(state, index, clock, energy, reduced);
        heights[index] = height + (target - height) * ease;
        if (Math.abs(target - heights[index]) > 0.1) settled = false;
      });
      const targetColor = colorOf(state);
      color = blend(color, targetColor, colorEase);
      if (distance(color, targetColor) > 0.5) settled = false;
      const targetGlow = state === "off" ? 0 : 0.35 + 0.65 * energy;
      glow += (targetGlow - glow) * ease;
      if (Math.abs(targetGlow - glow) > 0.01) settled = false;

      paint(context, heights, color, colorOf("processing"), glow);
      running = moving || !settled || energy > 0.002;
      frame = running ? requestAnimationFrame(step) : 0;
    };
    wake.current = () => {
      if (running) return;
      running = true;
      last = performance.now();
      frame = requestAnimationFrame(step);
    };
    step(last);
    return () => {
      cancelAnimationFrame(frame);
      wake.current = () => {};
    };
  }, []);

  return (
    <canvas
      ref={canvas}
      className="orb"
      data-state={state}
      style={{ width: SIZE, height: SIZE }}
      aria-hidden="true"
    />
  );
}

/** How tall a bar wants to be in a state. Bars never go below a dot. */
function targetHeight(
  state: VoiceState,
  index: number,
  time: number,
  energy: number,
  reduced: boolean,
): number {
  const shape = PROFILE[index] ?? 0;
  const sway = reduced ? 0.5 : 0.5 + 0.5 * Math.sin(time * 2.6 + index * 0.9);
  let scale: number;
  switch (state) {
    case "off":
      scale = 0.12;
      break;
    case "listening":
      scale = 0.28 + 0.12 * sway + 0.6 * energy;
      break;
    case "processing": {
      const wave = reduced
        ? 0.5
        : 0.5 + 0.5 * Math.sin(time * 5 - index * 0.75);
      return BAR_WIDTH + (MAX_HEIGHT * 0.55 - BAR_WIDTH) * wave;
    }
    case "responding":
      scale = 0.35 + 0.15 * sway + 0.5 * Math.min(1, energy * 1.6);
      break;
  }
  return Math.max(BAR_WIDTH, MAX_HEIGHT * shape * Math.min(1, scale));
}

function paint(
  context: CanvasRenderingContext2D,
  heights: number[],
  color: Rgb,
  accent: Rgb,
  glow: number,
) {
  context.clearRect(0, 0, SIZE, SIZE);
  const width = PROFILE.length * BAR_WIDTH + (PROFILE.length - 1) * BAR_GAP;
  const left = CENTER - width / 2;
  context.fillStyle = shade(context, color, accent, width / 2);
  context.shadowColor = rgb(color, 0.6 * glow);
  context.shadowBlur = 18 * glow;
  heights.forEach((height, index) => {
    const x = left + index * (BAR_WIDTH + BAR_GAP);
    context.beginPath();
    context.roundRect(x, CENTER - height / 2, BAR_WIDTH, height, BAR_WIDTH / 2);
    context.fill();
  });
}

const WHITE: Rgb = [255, 255, 255];
const GRADIENT_STOPS = 8;

/** A radial gradient from a light tint at the centre, through the colour, to a shade leaning
 * toward the accent at the edges. Stops follow a smoothstep curve so the blend is non-linear. */
function shade(
  context: CanvasRenderingContext2D,
  color: Rgb,
  accent: Rgb,
  radius: number,
): CanvasGradient {
  const tint = blend(color, WHITE, 0.45);
  const deep = blend(color, accent, 0.35);
  const gradient = context.createRadialGradient(
    CENTER,
    CENTER,
    0,
    CENTER,
    CENTER,
    radius,
  );
  for (let index = 0; index <= GRADIENT_STOPS; index++) {
    const along = index / GRADIENT_STOPS;
    const eased = along * along * (3 - 2 * along);
    const stop =
      eased < 0.5
        ? blend(tint, color, eased * 2)
        : blend(color, deep, eased * 2 - 1);
    gradient.addColorStop(along, rgb(stop));
  }
  return gradient;
}

function blend(from: Rgb, to: Rgb, amount: number): Rgb {
  return [
    from[0] + (to[0] - from[0]) * amount,
    from[1] + (to[1] - from[1]) * amount,
    from[2] + (to[2] - from[2]) * amount,
  ];
}

function distance(a: Rgb, b: Rgb): number {
  return Math.max(
    Math.abs(a[0] - b[0]),
    Math.abs(a[1] - b[1]),
    Math.abs(a[2] - b[2]),
  );
}

function rgb([red, green, blue]: Rgb, alpha = 1): string {
  return `rgba(${red}, ${green}, ${blue}, ${alpha})`;
}

/** Reads a `#rrggbb` custom property value. */
function parseColor(value: string): Rgb {
  const hex = value.trim().replace("#", "");
  return [0, 2, 4].map((offset) =>
    parseInt(hex.slice(offset, offset + 2), 16),
  ) as Rgb;
}

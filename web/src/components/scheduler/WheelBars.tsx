import type * as React from "react";
import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { useI18n } from "@/lib/i18n";
import type { Address } from "@/types/scheduler";
import { type BarLayout, barLayout, groupColor, occupancy, outcomeTone, rings, route, type Wheel } from "./model";

/** A recorded move to replay: `from` → `to`, either end absent when the job entered or left. */
export type Replay = { key: number; id: string; from?: Address; to?: Address };

type Point = readonly [number, number];

const MIN_WIDTH = 640;

const reducedMotion = (): boolean =>
  typeof window !== "undefined" && window.matchMedia?.("(prefers-reduced-motion: reduce)").matches === true;

/** Width of the element, so the drawing keeps a 1:1 scale and readable labels. */
function useWidth(ref: React.RefObject<HTMLElement | null>, fallback: number): number {
  const [width, setWidth] = useState(fallback);
  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    setWidth(Math.round(el.getBoundingClientRect().width) || fallback);
    const observer = new ResizeObserver(([entry]) => {
      if (entry) setWidth(Math.round(entry.contentRect.width) || fallback);
    });
    observer.observe(el);
    return () => observer.disconnect();
  }, [ref, fallback]);
  return width;
}

const poly = (points: readonly Point[]): string => points.map(([x, y]) => `${x},${y}`).join(" ");

/** The floor parallelogram of `w` wide starting at (x, y). */
function floor(layout: BarLayout, x: number, y: number, w: number): string {
  const [dx, dy] = layout.depth;
  return poly([
    [x, y],
    [x + w, y],
    [x + w + dx, y + dy],
    [x + dx, y + dy],
  ]);
}

/** Middle of a tile's floor, raised by `lift`. */
function tileCentre(layout: BarLayout, [level, slot]: Address, lift = 0): Point {
  const { x, y, w } = layout.tile(level, layout.column(level, slot));
  return [x + w / 2 + layout.depth[0] / 2, y + layout.depth[1] / 2 - lift];
}

/**
 * The wheel as a 3D bar view: one strip of slots per level, level 1 (the finest) in front and
 * deeper levels behind it. Each job is a block standing on its physical slot; the accent tile
 * is each level's current slot.
 */
export function WheelBars({
  wheel,
  tick,
  focus,
  onFocus,
  replay,
  labelOf,
}: {
  wheel: Wheel;
  /** Fractional tick of the interpolated clock. */
  tick: number;
  focus: string;
  onFocus: (id: string) => void;
  replay: Replay | null;
  labelOf: (id: string) => string;
}): React.JSX.Element {
  const { m } = useI18n();
  const t = m.scheduler;
  const box = useRef<HTMLDivElement>(null);
  // Narrow screens scroll sideways rather than squeezing 64 columns into slivers.
  const width = Math.max(MIN_WIDTH, useWidth(box, 720));
  const [animate, setAnimate] = useState(false);
  useEffect(() => setAnimate(!reducedMotion()), []);
  // SMIL times count from when the svg was created, so a replay starts its animations itself.
  const replayGroup = useRef<SVGGElement>(null);
  useEffect(() => {
    if (!animate) return;
    for (const el of replayGroup.current?.querySelectorAll<SVGAnimationElement>("animate, animateMotion") ?? []) {
      el.beginElementAt(Number(el.dataset.delay ?? 0));
    }
  }, [animate, replay?.key]);

  const drawn = rings(wheel, tick);
  const bins = occupancy(wheel, drawn.length);
  // Jobs per display column, so merged slots stack instead of overlapping.
  const probe = barLayout(drawn, width);
  const stacks = new Map<string, string[]>();
  for (const [key, ids] of bins) {
    const [level, slot] = key.split(":").map(Number) as [number, number];
    const col = `${level}:${probe.column(level, slot)}`;
    stacks.set(col, [...(stacks.get(col) ?? []), ...ids]);
  }
  const tallest = Math.max(1, ...[...stacks.values()].map((ids) => ids.length));
  const layout = barLayout(drawn, width, tallest);
  const [dx, dy] = layout.depth;
  const tops = new Map<string, Point>();
  const dim = focus !== "" && wheel.jobs[focus]?.bucket != null;

  const rows = [...drawn].reverse().map((ring) => {
    const strip = layout.strip(ring.level);
    const columns = layout.columns(ring.level);
    const cursor = layout.tile(ring.level, layout.column(ring.level, Math.floor(ring.cursor)));
    const blocks: React.JSX.Element[] = [];
    for (let col = 0; col < columns; col++) {
      const ids = stacks.get(`${ring.level}:${col}`);
      if (!ids) continue;
      const { x, y, w } = layout.tile(ring.level, col);
      const pad = Math.min(1.5, w * 0.15);
      const bw = Math.max(2, w - pad * 2);
      const [px, py] = [dx * 0.7, dy * 0.7];
      const fx = x + pad + dx * 0.15;
      const fy = y + dy * 0.15;
      ids.forEach((id, i) => {
        const job = wheel.jobs[id];
        if (!job) return;
        const color = groupColor(job.group);
        const bottom = fy - i * layout.unit;
        const top = bottom - layout.unit;
        const last = i === ids.length - 1;
        const selected = id === focus;
        tops.set(id, [fx + bw / 2 + px / 2, top + py / 2]);
        const failing = job.last !== null && outcomeTone(job.last) === "err";
        const label = [labelOf(id), `L${job.bucket?.[0]} #${job.bucket?.[1]}`, failing && job.last ? t.term(job.last) : ""]
          .filter(Boolean)
          .join(" · ");
        blocks.push(
          <g
            key={id}
            role="button"
            tabIndex={0}
            aria-label={label}
            aria-pressed={selected}
            opacity={dim && !selected ? 0.3 : 1}
            className="cursor-pointer outline-none [&:focus-visible>rect:first-of-type]:stroke-[var(--lg-accent)]"
            onClick={() => onFocus(selected ? "" : id)}
            onKeyDown={(e) => {
              if (e.key === "Enter" || e.key === " ") {
                e.preventDefault();
                onFocus(selected ? "" : id);
              }
            }}
          >
            <title>{label}</title>
            <rect x={fx - 4} y={top + py - 2} width={bw + px + 8} height={bottom - top - py + 4} fill="transparent" />
            <polygon
              points={poly([
                [fx + bw, bottom],
                [fx + bw + px, bottom + py],
                [fx + bw + px, top + py],
                [fx + bw, top],
              ])}
              style={{ fill: `color-mix(in srgb, ${color} 72%, black)` }}
            />
            <rect x={fx} y={top} width={bw} height={layout.unit} style={{ fill: color }} stroke="var(--lg-surface)" strokeWidth={0.75} />
            {last && (
              <polygon
                points={poly([
                  [fx, top],
                  [fx + bw, top],
                  [fx + bw + px, top + py],
                  [fx + px, top + py],
                ])}
                style={{ fill: `color-mix(in srgb, ${color} 62%, white)` }}
              />
            )}
            {selected && (
              <rect x={fx - 1} y={top - 1} width={bw + 2} height={layout.unit + 2} fill="none" stroke="var(--lg-fg)" strokeWidth={1.5} />
            )}
            {failing && <circle cx={fx + bw} cy={top} r={3.25} fill="var(--lg-err)" stroke="var(--lg-surface)" strokeWidth={1.25} />}
          </g>,
        );
      });
    }
    const separators: React.JSX.Element[] = [];
    for (let col = 1; col < columns; col++) {
      const { x, y } = layout.tile(ring.level, col);
      const major = col % 8 === 0;
      separators.push(
        <line
          key={col}
          x1={x}
          y1={y}
          x2={x + dx}
          y2={y + dy}
          stroke={major ? "var(--lg-line-strong)" : "var(--lg-line)"}
          strokeOpacity={major ? 1 : 0.7}
        />,
      );
    }
    return (
      <g key={ring.level}>
        <polygon points={floor(layout, strip.x, strip.y, strip.length)} fill="var(--lg-sunken)" stroke="var(--lg-line-strong)" />
        <rect x={strip.x} y={strip.y} width={strip.length} height={3} fill="var(--lg-line)" />
        {separators}
        <polygon
          points={floor(layout, cursor.x, cursor.y, cursor.w)}
          fill="var(--lg-accent-soft)"
          stroke="var(--lg-accent)"
          strokeWidth={1.25}
        />
        <text x={strip.x - 8} y={strip.y + dy / 2 + 4} textAnchor="end" className="lg-num" fontSize={11} fill="var(--lg-fg-3)">
          L{ring.level}
        </text>
        <text x={strip.x + strip.length + dx + 8} y={strip.y + dy / 2 + 4} fontSize={11} fill="var(--lg-fg-4)">
          {t.wheel.perSlot(t.roughSpan(ring.stride * wheel.config.tick_ms))}
        </text>
        {blocks}
      </g>
    );
  });

  // Where the focused job has been since it was scheduled, ending on its block.
  const path = focus ? route(wheel, focus).filter(([level]) => level <= drawn.length) : [];
  const trail: Point[] = path.map((a, i) => (i === path.length - 1 && tops.has(focus) ? tops.get(focus)! : tileCentre(layout, a)));
  const within = (a?: Address) => (a && a[0] <= drawn.length ? a : undefined);
  const from = within(replay?.from);
  const to = within(replay?.to);
  const start = from && tileCentre(layout, from, layout.unit / 2);
  const end = to && tileCentre(layout, to, layout.unit / 2);
  const move = start && end ? `M ${start[0]} ${start[1]} L ${end[0]} ${end[1]}` : null;
  const pulse = end ?? start;

  return (
    <div ref={box} className="w-full overflow-x-auto">
      <svg width={layout.width} height={layout.height} viewBox={`0 0 ${layout.width} ${layout.height}`} role="group" aria-label={t.wheel.aria} className="block select-none overflow-visible">
        {rows}
        {trail.length > 1 && (
          <g aria-label={t.wheel.route} fill="none" stroke="var(--lg-accent)">
            <polyline points={poly(trail)} strokeWidth={1.5} strokeDasharray="4 3" />
            {trail.slice(0, -1).map(([x, y], i) => (
              <circle key={i} cx={x} cy={y} r={3} fill="var(--lg-surface)" />
            ))}
          </g>
        )}
        {replay && (
          <g key={replay.key} ref={replayGroup} fill="none" stroke="var(--lg-accent)">
            {move && <path d={move} strokeWidth={1.5} markerEnd="url(#lg-bar-arrow)" />}
            {pulse && (
              <circle cx={pulse[0]} cy={pulse[1]} r={8} strokeWidth={1.5}>
                {animate && (
                  <>
                    <animate attributeName="r" from="4" to="12" dur="0.9s" begin="indefinite" data-delay="0.4" repeatCount="2" fill="freeze" />
                    <animate attributeName="opacity" from="1" to="0" dur="0.9s" begin="indefinite" data-delay="0.4" repeatCount="2" fill="freeze" />
                  </>
                )}
              </circle>
            )}
            {move && animate && (
              <circle r={3.5} fill="var(--lg-accent)" stroke="none">
                <animateMotion dur="0.8s" begin="indefinite" repeatCount="1" fill="freeze" path={move} />
              </circle>
            )}
          </g>
        )}
        <defs>
          <marker id="lg-bar-arrow" viewBox="0 0 8 8" refX="7" refY="4" markerWidth="7" markerHeight="7" orient="auto-start-reverse">
            <path d="M 0 0 L 8 4 L 0 8 z" fill="var(--lg-accent)" />
          </marker>
        </defs>
      </svg>
    </div>
  );
}

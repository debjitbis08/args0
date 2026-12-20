import { Progress } from "@ark-ui/solid/progress";
import { createMemo, type JSX } from "solid-js";

export type MeterLevel = "ok" | "warn" | "danger";

export interface MeterProps {
  value: number;
  min?: number;
  max?: number;
  warnAt?: number;
  dangerAt?: number;
  level?: MeterLevel;
  class?: string;
  "aria-label"?: string;
  children?: JSX.Element;
}

export function Meter(props: MeterProps) {
  const min = () => props.min ?? 0;
  const max = () => props.max ?? 100;
  const clamped = () => {
    const raw = Number.isFinite(props.value) ? props.value : min();
    return Math.min(max(), Math.max(min(), raw));
  };

  const level = createMemo<MeterLevel>(() => {
    if (props.level) return props.level;
    const span = max() - min();
    const pct = span > 0 ? ((clamped() - min()) / span) * 100 : 0;
    if (pct >= (props.dangerAt ?? 95)) return "danger";
    if (pct >= (props.warnAt ?? 80)) return "warn";
    return "ok";
  });

  const cls = () => (props.class ? `ui-meter ${props.class}` : "ui-meter");

  return (
    <Progress.Root
      class={cls()}
      value={clamped()}
      min={min()}
      max={max()}
      data-level={level()}
    >
      <Progress.Track class="ui-meter-track" aria-label={props["aria-label"]}>
        <Progress.Range class="ui-meter-range" />
        {props.children}
      </Progress.Track>
    </Progress.Root>
  );
}

import { createMemo, Index, Match, Show, Switch } from "solid-js";
import type { ToolCallState } from "../types";
import { formatDurationMs, totalToolDurationMs } from "../utils/duration";
import {
  buildTurnSegments,
  lastToolGroupIndex,
  type TurnSegment,
} from "../utils/turnSegments";
import MarkdownView from "./MarkdownView";
import ToolCallList from "./ToolCallList";

function ToolGroup(props: {
  calls: ToolCallState[];
  live: boolean;
  open: boolean;
}) {
  const total = createMemo(() => totalToolDurationMs(props.calls));
  return (
    <details class="tool-log" open={props.open}>
      <summary>
        {props.calls.length} tool call{props.calls.length === 1 ? "" : "s"}
        <Show when={total() !== null}>
          <span class="tool-duration">
            {" · "}
            {formatDurationMs(total() ?? 0)}
          </span>
        </Show>
      </summary>
      <ToolCallList calls={props.calls} live={props.live} />
    </details>
  );
}

/**
 * A turn's text and tool calls in arrival order. Consecutive tool calls collapse into a
 * group; while `live`, only the latest group starts expanded (older ones fold away as the
 * turn moves on). Finished turns start with every group collapsed.
 */
export default function TurnTimeline(props: {
  text: string;
  calls: ToolCallState[];
  live?: boolean;
  clean?: (slice: string) => string;
}) {
  const segments = createMemo<TurnSegment[]>(() =>
    buildTurnSegments(props.text, props.calls, props.clean)
  );
  const currentGroup = createMemo(() =>
    props.live ? lastToolGroupIndex(segments()) : -1
  );
  return (
    <div class="turn-timeline">
      {/* Index (not For): segments are rebuilt on every delta; keep DOM + open state. */}
      <Index each={segments()}>
        {(seg, i) => {
          // Memoized so streaming deltas don't re-apply `open` over a manual toggle.
          const isCurrent = createMemo(() => currentGroup() === i);
          return (
            <Switch>
              <Match when={seg().kind === "text" && seg()}>
                {(s) => (
                  <MarkdownView
                    content={(s() as { text: string }).text}
                    breaks={true}
                  />
                )}
              </Match>
              <Match when={seg().kind === "tools" && seg()}>
                {(s) => (
                  <ToolGroup
                    calls={(s() as { calls: ToolCallState[] }).calls}
                    live={Boolean(props.live)}
                    open={isCurrent()}
                  />
                )}
              </Match>
            </Switch>
          );
        }}
      </Index>
    </div>
  );
}

import { SegmentGroup as ArkSegmentGroup } from "@ark-ui/solid/segment-group";
import { For, type JSX } from "solid-js";

export interface SegmentOption<T extends string = string> {
  value: T;
  label: JSX.Element;
  disabled?: boolean;
  title?: string;
}

export interface SegmentGroupProps<T extends string = string> {
  value: T;
  onValueChange: (value: T) => void;
  options: readonly SegmentOption<T>[];
  "aria-label"?: string;
  class?: string;
}

export function SegmentGroup<T extends string = string>(
  props: SegmentGroupProps<T>
) {
  return (
    <ArkSegmentGroup.Root
      value={props.value}
      onValueChange={(details) => {
        if (details.value != null) {
          props.onValueChange(details.value as T);
        }
      }}
      aria-label={props["aria-label"]}
      class={`ui-seg-root ${props.class ?? ""}`.trim()}
    >
      <For each={props.options}>
        {(opt) => (
          <ArkSegmentGroup.Item
            value={opt.value}
            disabled={opt.disabled}
            title={opt.title}
            class="ui-seg-item"
          >
            <ArkSegmentGroup.ItemText>{opt.label}</ArkSegmentGroup.ItemText>
            <ArkSegmentGroup.ItemControl />
            <ArkSegmentGroup.ItemHiddenInput />
          </ArkSegmentGroup.Item>
        )}
      </For>
    </ArkSegmentGroup.Root>
  );
}

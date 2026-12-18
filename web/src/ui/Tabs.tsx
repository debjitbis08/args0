import { Tabs as ArkTabs } from "@ark-ui/solid/tabs";
import { For, type JSX } from "solid-js";

export interface TabItem<T extends string = string> {
  value: T;
  label: JSX.Element;
  content: JSX.Element;
  disabled?: boolean;
}

export interface TabsProps<T extends string = string> {
  value?: T;
  defaultValue?: T;
  onValueChange?: (value: T) => void;
  items: readonly TabItem<T>[];
  class?: string;
}

export function Tabs<T extends string = string>(props: TabsProps<T>) {
  return (
    <ArkTabs.Root
      value={props.value}
      defaultValue={props.defaultValue ?? props.items[0]?.value}
      onValueChange={(details) => props.onValueChange?.(details.value as T)}
      class={`ui-tabs-root ${props.class ?? ""}`.trim()}
    >
      <ArkTabs.List class="ui-tabs-list">
        <For each={props.items}>
          {(item) => (
            <ArkTabs.Trigger
              value={item.value}
              disabled={item.disabled}
              class="ui-tabs-trigger"
            >
              {item.label}
            </ArkTabs.Trigger>
          )}
        </For>
      </ArkTabs.List>
      <For each={props.items}>
        {(item) => (
          <ArkTabs.Content value={item.value} class="ui-tabs-content">
            {item.content}
          </ArkTabs.Content>
        )}
      </For>
    </ArkTabs.Root>
  );
}

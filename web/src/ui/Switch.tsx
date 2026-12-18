import { Switch as ArkSwitch } from "@ark-ui/solid/switch";
import { Show, type JSX } from "solid-js";

export interface SwitchProps {
  checked?: boolean;
  defaultChecked?: boolean;
  onCheckedChange?: (checked: boolean) => void;
  disabled?: boolean;
  label?: JSX.Element;
  class?: string;
}

export function Switch(props: SwitchProps) {
  return (
    <ArkSwitch.Root
      checked={props.checked}
      defaultChecked={props.defaultChecked}
      disabled={props.disabled}
      onCheckedChange={(details) => props.onCheckedChange?.(details.checked)}
      class={`ui-switch-root ${props.class ?? ""}`.trim()}
    >
      <ArkSwitch.Control class="ui-switch-control">
        <ArkSwitch.Thumb class="ui-switch-thumb" />
      </ArkSwitch.Control>
      <Show when={props.label}>
        <ArkSwitch.Label class="ui-switch-label">{props.label}</ArkSwitch.Label>
      </Show>
      <ArkSwitch.HiddenInput />
    </ArkSwitch.Root>
  );
}

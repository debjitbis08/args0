import { Checkbox as ArkCheckbox } from "@ark-ui/solid/checkbox";
import { Show, type JSX } from "solid-js";

export interface CheckboxProps {
  checked?: boolean;
  defaultChecked?: boolean;
  onCheckedChange?: (checked: boolean) => void;
  disabled?: boolean;
  label?: JSX.Element;
  class?: string;
}

export function Checkbox(props: CheckboxProps) {
  return (
    <ArkCheckbox.Root
      checked={props.checked}
      defaultChecked={props.defaultChecked}
      disabled={props.disabled}
      onCheckedChange={(details) =>
        props.onCheckedChange?.(details.checked === true)
      }
      class={`ui-checkbox-root ${props.class ?? ""}`.trim()}
    >
      <ArkCheckbox.Control class="ui-checkbox-control">
        <ArkCheckbox.Indicator class="ui-checkbox-indicator">
          <svg
            viewBox="0 0 12 12"
            width="11"
            height="11"
            fill="none"
            stroke="currentColor"
            stroke-width="2"
            stroke-linecap="round"
            stroke-linejoin="round"
            aria-hidden="true"
          >
            <polyline points="2 6.5 4.8 9.2 10 3" />
          </svg>
        </ArkCheckbox.Indicator>
      </ArkCheckbox.Control>
      <Show when={props.label}>
        <ArkCheckbox.Label class="ui-checkbox-label">
          {props.label}
        </ArkCheckbox.Label>
      </Show>
      <ArkCheckbox.HiddenInput />
    </ArkCheckbox.Root>
  );
}

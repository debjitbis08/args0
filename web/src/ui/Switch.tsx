import { Switch as ArkSwitch } from "@ark-ui/solid/switch";
import { Show, splitProps, type ComponentProps, type JSX } from "solid-js";

export interface SwitchProps {
  checked?: boolean;
  defaultChecked?: boolean;
  onCheckedChange?: (checked: boolean) => void;
  disabled?: boolean;
  label?: JSX.Element;
  thumbIcon?: JSX.Element;
  title?: string;
  class?: string;
}

function joinClass(base: string, extra?: string) {
  return extra ? `${base} ${extra}` : base;
}

function SwitchRoot(props: ComponentProps<typeof ArkSwitch.Root>) {
  const [local, rest] = splitProps(props, ["class"]);
  return (
    <ArkSwitch.Root
      {...rest}
      class={joinClass("ui-switch-root", local.class)}
    />
  );
}

function SwitchControl(props: ComponentProps<typeof ArkSwitch.Control>) {
  const [local, rest] = splitProps(props, ["class"]);
  return (
    <ArkSwitch.Control
      {...rest}
      class={joinClass("ui-switch-control", local.class)}
    />
  );
}

function SwitchThumb(props: ComponentProps<typeof ArkSwitch.Thumb>) {
  const [local, rest] = splitProps(props, ["class"]);
  return (
    <ArkSwitch.Thumb
      {...rest}
      class={joinClass("ui-switch-thumb", local.class)}
    />
  );
}

function SwitchLabel(props: ComponentProps<typeof ArkSwitch.Label>) {
  const [local, rest] = splitProps(props, ["class"]);
  return (
    <ArkSwitch.Label
      {...rest}
      class={joinClass("ui-switch-label", local.class)}
    />
  );
}

function SwitchBase(props: SwitchProps) {
  return (
    <SwitchRoot
      checked={props.checked}
      defaultChecked={props.defaultChecked}
      disabled={props.disabled}
      onCheckedChange={(details) => props.onCheckedChange?.(details.checked)}
      title={props.title}
      class={props.class}
    >
      <SwitchControl>
        <SwitchThumb>{props.thumbIcon}</SwitchThumb>
      </SwitchControl>
      <Show when={props.label}>
        <SwitchLabel>{props.label}</SwitchLabel>
      </Show>
      <ArkSwitch.HiddenInput />
    </SwitchRoot>
  );
}

export const Switch = Object.assign(SwitchBase, {
  ...ArkSwitch,
  Root: SwitchRoot,
  Control: SwitchControl,
  Thumb: SwitchThumb,
  Label: SwitchLabel,
  HiddenInput: ArkSwitch.HiddenInput,
});

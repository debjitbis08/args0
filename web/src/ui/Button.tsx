import { Show, splitProps, type JSX } from "solid-js";
import { Lamp, type LampColor } from "./Lamp";

export type ButtonVariant = "default" | "primary" | "destructive" | "ghost";
export type ButtonSize = "md" | "sm";

export interface ButtonProps extends JSX.ButtonHTMLAttributes<HTMLButtonElement> {
  variant?: ButtonVariant;
  size?: ButtonSize;
  pressed?: boolean;
  /** Render a hardware indicator lamp inside the button. */
  lamp?: LampColor;
  /** Explicitly light the lamp (also lit automatically while `pending` is true). */
  lampOn?: boolean;
  /** Put the button in a waiting state: disables clicks, lights and blinks the lamp. */
  pending?: boolean;
  /** Alternate label shown while `pending` is true. */
  pendingLabel?: JSX.Element;
}

export function Button(props: ButtonProps) {
  const [local, rest] = splitProps(props, [
    "variant",
    "size",
    "pressed",
    "lamp",
    "lampOn",
    "pending",
    "pendingLabel",
    "class",
    "type",
    "disabled",
    "children",
  ]);

  const hasLamp = () => Boolean(local.lamp || local.pending);

  const cls = () => {
    const parts = ["ui-btn"];
    if (local.variant && local.variant !== "default") {
      parts.push(`ui-btn--${local.variant}`);
    }
    if (local.size === "sm") {
      parts.push("ui-btn--sm");
    }
    if (hasLamp()) {
      parts.push("ui-btn--lamp");
    }
    if (local.class) {
      parts.push(local.class);
    }
    return parts.join(" ");
  };

  return (
    <button
      type={local.type ?? "button"}
      class={cls()}
      disabled={local.disabled || local.pending}
      aria-busy={local.pending ? "true" : undefined}
      data-pressed={local.pressed ? "true" : undefined}
      data-pending={local.pending ? "true" : undefined}
      {...rest}
    >
      <Show when={hasLamp()}>
        <Lamp
          color={local.lamp ?? "amber"}
          on={local.pending || local.lampOn}
          blink={local.pending}
          class="ui-btn-lamp"
        />
      </Show>
      <Show
        when={local.pending && local.pendingLabel != null}
        fallback={local.children}
      >
        {local.pendingLabel}
      </Show>
    </button>
  );
}

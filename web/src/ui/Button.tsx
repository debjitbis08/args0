import { splitProps, type JSX } from "solid-js";

export type ButtonVariant = "default" | "primary" | "destructive" | "ghost";
export type ButtonSize = "md" | "sm";

export interface ButtonProps extends JSX.ButtonHTMLAttributes<HTMLButtonElement> {
  variant?: ButtonVariant;
  size?: ButtonSize;
  pressed?: boolean;
}

export function Button(props: ButtonProps) {
  const [local, rest] = splitProps(props, [
    "variant",
    "size",
    "pressed",
    "class",
    "type",
  ]);

  const cls = () => {
    const parts = ["ui-btn"];
    if (local.variant && local.variant !== "default") {
      parts.push(`ui-btn--${local.variant}`);
    }
    if (local.size === "sm") {
      parts.push("ui-btn--sm");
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
      data-pressed={local.pressed ? "true" : undefined}
      {...rest}
    />
  );
}

import { Show, splitProps, type JSX } from "solid-js";

export type LampColor = "green" | "amber" | "red" | "blue" | "purple" | "neutral";

export interface LampProps extends JSX.HTMLAttributes<HTMLSpanElement> {
  color?: LampColor;
  on?: boolean;
  blink?: boolean;
  label?: string;
}

export function Lamp(props: LampProps) {
  const [local, rest] = splitProps(props, [
    "color",
    "on",
    "blink",
    "label",
    "class",
  ]);

  const cls = () => (local.class ? `ui-lamp ${local.class}` : "ui-lamp");
  const color = () => local.color ?? "green";
  const phaseDelay = `-${(Math.random() * 12).toFixed(2)}s`;

  const indicatorStyle = (
    extraStyle: JSX.HTMLAttributes<HTMLSpanElement>["style"]
  ): JSX.HTMLAttributes<HTMLSpanElement>["style"] => {
    if (!local.blink) return extraStyle;
    if (typeof extraStyle === "string") {
      return `${extraStyle};--lamp-delay:${phaseDelay}`;
    }
    return {
      ...(extraStyle ?? {}),
      "--lamp-delay": phaseDelay,
    };
  };

  const indicator = (extraProps?: JSX.HTMLAttributes<HTMLSpanElement>) => (
    <span
      class={cls()}
      data-lamp={color()}
      data-on={local.on ? "" : undefined}
      data-blink={local.blink ? "" : undefined}
      aria-hidden={local.label || !rest["aria-label"] ? "true" : undefined}
      {...extraProps}
      style={indicatorStyle(extraProps?.style)}
    />
  );

  return (
    <Show when={local.label} fallback={indicator(rest)}>
      <span class="ui-lamp-field" {...rest}>
        {indicator()}
        <span>{local.label}</span>
      </span>
    </Show>
  );
}

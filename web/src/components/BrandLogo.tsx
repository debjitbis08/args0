import { Show } from "solid-js";

export default function BrandLogo(props: {
  size?: "sm" | "md" | "lg";
  onClick?: () => void;
}) {
  const sizeClass = () => (props.size ? `brand-logo-${props.size}` : "brand-logo-md");

  const inner = (
    <>
      <span class="brand-ident">args</span>
      <span class="brand-bracket">[</span>
      <span class="brand-index">0</span>
      <span class="brand-bracket">]</span>
    </>
  );

  return (
    <Show
      when={props.onClick}
      fallback={<span class={`brand-logo ${sizeClass()}`}>{inner}</span>}
    >
      <button
        type="button"
        class={`brand-logo brand-logo-btn ${sizeClass()}`}
        onClick={() => props.onClick?.()}
        title="args[0] — Return to Stream"
      >
        {inner}
      </button>
    </Show>
  );
}

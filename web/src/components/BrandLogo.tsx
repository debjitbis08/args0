import { Show } from "solid-js";

/** Tabler Icons "sailboat-2" outline (MIT), inlined to avoid an icon dependency. */
export function SailboatIcon(props: { class?: string }) {
  return (
    <svg
      class={props.class}
      xmlns="http://www.w3.org/2000/svg"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      stroke-width="2"
      stroke-linecap="round"
      stroke-linejoin="round"
      aria-hidden="true"
    >
      <path d="M2 20a2.4 2.4 0 0 0 2 1a2.4 2.4 0 0 0 2 -1a2.4 2.4 0 0 1 2 -1a2.4 2.4 0 0 1 2 1a2.4 2.4 0 0 0 2 1a2.4 2.4 0 0 0 2 -1a2.4 2.4 0 0 1 2 -1a2.4 2.4 0 0 1 2 1a2.4 2.4 0 0 0 2 1a2.4 2.4 0 0 0 2 -1" />
      <path d="M4 18l-1 -3h18l-1 3" />
      <path d="M12 11v4" />
      <path d="M7 3c1.333 2.667 1.333 5.333 0 8h10c1.333 -2.667 1.333 -5.333 0 -8" />
      <path d="M6 3h12" />
    </svg>
  );
}

export default function BrandLogo(props: {
  size?: "sm" | "md" | "lg";
  onClick?: () => void;
}) {
  const sizeClass = () => (props.size ? `brand-logo-${props.size}` : "brand-logo-md");

  const inner = (
    <>
      <SailboatIcon class="brand-mark" />
      <span class="brand-text">
        <span class="brand-ident">args</span>
        <span class="brand-bracket">[</span>
        <span class="brand-index">0</span>
        <span class="brand-bracket">]</span>
      </span>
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

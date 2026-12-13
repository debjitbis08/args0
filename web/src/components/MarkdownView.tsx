import { createMemo } from "solid-js";
import { renderMarkdownToHtml } from "../utils/markdownRender";

export default function MarkdownView(props: {
  content: string;
  breaks?: boolean;
  class?: string;
}) {
  const html = createMemo(() =>
    renderMarkdownToHtml(props.content, { breaks: props.breaks ?? true })
  );

  const handleClick = async (e: MouseEvent) => {
    const target = e.target;
    if (!(target instanceof HTMLElement)) return;
    const btn = target.closest(".md-code-copy");
    if (!(btn instanceof HTMLButtonElement)) return;
    const block = btn.closest(".md-code-block");
    const codeEl = block?.querySelector("pre.md-code > code");
    const text = codeEl?.textContent ?? "";
    try {
      if (navigator.clipboard) {
        await navigator.clipboard.writeText(text);
        btn.textContent = "Copied";
        setTimeout(() => {
          btn.textContent = "Copy";
        }, 1400);
      }
    } catch {
      // ignore clipboard errors
    }
  };

  return (
    <div
      class={`md-view ${props.class ?? ""}`}
      innerHTML={html()}
      onClick={handleClick}
    />
  );
}

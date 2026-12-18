import { Collapsible as ArkCollapsible } from "@ark-ui/solid/collapsible";
import type { JSX } from "solid-js";

export interface CollapsibleProps {
  title: JSX.Element;
  open?: boolean;
  defaultOpen?: boolean;
  onOpenChange?: (open: boolean) => void;
  children: JSX.Element;
  class?: string;
}

export function Collapsible(props: CollapsibleProps) {
  return (
    <ArkCollapsible.Root
      open={props.open}
      defaultOpen={props.defaultOpen}
      onOpenChange={(details) => props.onOpenChange?.(details.open)}
      class={`ui-collapsible-root ${props.class ?? ""}`.trim()}
    >
      <ArkCollapsible.Trigger class="ui-collapsible-trigger">
        <span>{props.title}</span>
        <span class="ui-collapsible-chevron" aria-hidden="true">
          ▶
        </span>
      </ArkCollapsible.Trigger>
      <ArkCollapsible.Content class="ui-collapsible-content">
        {props.children}
      </ArkCollapsible.Content>
    </ArkCollapsible.Root>
  );
}

import { Dialog as ArkDialog } from "@ark-ui/solid/dialog";
import { Portal } from "solid-js/web";
import { Show, type JSX } from "solid-js";

export interface DialogProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  title?: JSX.Element;
  children: JSX.Element;
  class?: string;
}

export function Dialog(props: DialogProps) {
  return (
    <ArkDialog.Root
      open={props.open}
      onOpenChange={(details) => props.onOpenChange(details.open)}
    >
      <Portal>
        <ArkDialog.Backdrop class="ui-dialog-backdrop" />
        <ArkDialog.Positioner class="ui-dialog-positioner">
          <ArkDialog.Content
            class={`ui-dialog-content ${props.class ?? ""}`.trim()}
          >
            <Show when={props.title}>
              <div class="ui-dialog-header">
                <ArkDialog.Title class="ui-dialog-title">
                  {props.title}
                </ArkDialog.Title>
                <ArkDialog.CloseTrigger class="ui-btn ui-btn--sm">
                  ×
                </ArkDialog.CloseTrigger>
              </div>
            </Show>
            <div class="ui-dialog-body">{props.children}</div>
          </ArkDialog.Content>
        </ArkDialog.Positioner>
      </Portal>
    </ArkDialog.Root>
  );
}

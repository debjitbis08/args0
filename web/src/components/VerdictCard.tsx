import { For, Show } from "solid-js";
import type { Verdict, VerdictKind } from "../types";
import MarkdownView from "./MarkdownView";

export function verdictLabel(kind: VerdictKind): string {
  switch (kind) {
    case "confirmed":
      return "Confirmed";
    case "artifact":
      return "Artifact";
    case "needs-this-null":
      return "Needs This Null";
    case "inconclusive":
      return "Inconclusive";
    case "approve":
      return "Approved";
    case "request-changes":
      return "Request Changes";
    case "needs-tests":
      return "Needs Tests";
    case "comment":
      return "Comment";
  }
}

export function isCodeReviewVerdict(v: Verdict): boolean {
  if (v.schema === "code-review") return true;
  if (
    v.verdict === "approve" ||
    v.verdict === "request-changes" ||
    v.verdict === "needs-tests" ||
    v.verdict === "comment"
  ) {
    return true;
  }
  return Boolean(
    v.summary?.trim() ||
      (v.findings?.length ?? 0) > 0 ||
      (v.checks_run?.length ?? 0) > 0 ||
      v.risks?.trim()
  );
}

export function VerdictBadge(props: { kind: VerdictKind }) {
  return (
    <span class={`verdict-badge verdict-${props.kind}`}>
      {verdictLabel(props.kind)}
    </span>
  );
}

export default function VerdictCard(props: {
  verdict: Verdict;
  role?: string | null;
  messageId?: number;
  refs?: number[];
  compact?: boolean;
  coderRole?: string;
  onCiteId?: (id: number) => void;
  onOpenFile?: (file: string, line?: number | null) => void;
  onFixFindings?: (prompt: string) => void;
}) {
  const isCodeReview = () => isCodeReviewVerdict(props.verdict);
  const coderName = () => props.coderRole?.trim() || "Coder";
  const canFix = () =>
    Boolean(props.onFixFindings) &&
    (props.verdict.verdict === "request-changes" ||
      props.verdict.verdict === "needs-tests");

  const hasDetails = () =>
    Boolean(
      props.verdict.null_test?.trim() ||
        props.verdict.null_result?.trim() ||
        props.verdict.evidence?.trim() ||
        props.verdict.reasoning?.trim() ||
        props.verdict.summary?.trim() ||
        props.verdict.risks?.trim() ||
        (props.verdict.checks_run?.length ?? 0) > 0 ||
        (props.verdict.findings?.length ?? 0) > 0
    );

  const Body = () => (
    <Show
      when={isCodeReview()}
      fallback={
        <dl class="verdict-grid">
          <Show when={props.verdict.null_test?.trim()}>
            <div class="verdict-row">
              <dt>Null Test</dt>
              <dd>
                <MarkdownView
                  content={props.verdict.null_test!}
                  breaks={true}
                  class="md-compact"
                />
              </dd>
            </div>
          </Show>
          <Show when={props.verdict.null_result?.trim()}>
            <div class="verdict-row">
              <dt>Null Result</dt>
              <dd>
                <MarkdownView
                  content={props.verdict.null_result!}
                  breaks={true}
                  class="md-compact"
                />
              </dd>
            </div>
          </Show>
          <Show when={props.verdict.evidence?.trim()}>
            <div class="verdict-row">
              <dt>Evidence</dt>
              <dd>
                <MarkdownView
                  content={props.verdict.evidence!}
                  breaks={true}
                  class="md-compact"
                />
              </dd>
            </div>
          </Show>
          <Show when={props.verdict.reasoning?.trim()}>
            <div class="verdict-row">
              <dt>Reasoning</dt>
              <dd>
                <MarkdownView
                  content={props.verdict.reasoning!}
                  breaks={true}
                  class="md-compact"
                />
              </dd>
            </div>
          </Show>
        </dl>
      }
    >
      <dl class="verdict-grid">
        <Show when={props.verdict.summary?.trim()}>
          <div class="verdict-row">
            <dt>Summary</dt>
            <dd>
              <MarkdownView
                content={props.verdict.summary!}
                breaks={true}
                class="md-compact"
              />
            </dd>
          </div>
        </Show>
        <Show when={(props.verdict.checks_run?.length ?? 0) > 0}>
          <div class="verdict-row">
            <dt>Checks</dt>
            <dd class="verdict-checks-list">
              <For each={props.verdict.checks_run}>
                {(chk) => (
                  <span
                    class={`pill check-pill check-${chk.status || "info"}`}
                    title={chk.detail || chk.status}
                  >
                    <strong>{chk.name}</strong>: {chk.status || "info"}
                    <Show when={chk.detail?.trim()}>
                      <span class="muted"> ({chk.detail})</span>
                    </Show>
                  </span>
                )}
              </For>
            </dd>
          </div>
        </Show>
        <Show when={(props.verdict.findings?.length ?? 0) > 0}>
          <div class="verdict-row">
            <dt>Findings</dt>
            <dd class="verdict-findings-list">
              <For each={props.verdict.findings}>
                {(f) => (
                  <div class="finding-item">
                    <div class="finding-meta">
                      <span
                        class={`pill sev-pill sev-${f.severity || "major"}`}
                      >
                        {f.severity || "major"}
                      </span>
                      <Show when={f.file}>
                        {(filePath) => (
                          <Show
                            when={props.onOpenFile}
                            fallback={
                              <code class="mono-small">
                                {filePath()}
                                {f.line ? `:${f.line}` : ""}
                              </code>
                            }
                          >
                            <button
                              type="button"
                              class="link-btn mono-small"
                              onClick={() =>
                                props.onOpenFile?.(filePath(), f.line ?? null)
                              }
                            >
                              {filePath()}
                              {f.line ? `:${f.line}` : ""}
                            </button>
                          </Show>
                        )}
                      </Show>
                    </div>
                    <div class="finding-msg">
                      <MarkdownView
                        content={f.message}
                        breaks={true}
                        class="md-compact"
                      />
                    </div>
                  </div>
                )}
              </For>
            </dd>
          </div>
        </Show>
        <Show when={props.verdict.risks?.trim()}>
          <div class="verdict-row">
            <dt>Risks</dt>
            <dd>
              <MarkdownView
                content={props.verdict.risks!}
                breaks={true}
                class="md-compact"
              />
            </dd>
          </div>
        </Show>
        <Show when={props.verdict.reasoning?.trim()}>
          <div class="verdict-row">
            <dt>Reasoning</dt>
            <dd>
              <MarkdownView
                content={props.verdict.reasoning!}
                breaks={true}
                class="md-compact"
              />
            </dd>
          </div>
        </Show>
      </dl>
    </Show>
  );

  return (
    <div class={`verdict-card verdict-box-${props.verdict.verdict}`}>
      <div class="verdict-hdr">
        <div class="verdict-hdr-left">
          <VerdictBadge kind={props.verdict.verdict} />
          <Show when={props.messageId}>
            {(id) => (
              <button
                type="button"
                class="id-btn"
                onClick={() => props.onCiteId?.(id())}
              >
                #{id()}
              </button>
            )}
          </Show>
          <Show when={props.role}>{(r) => <span class="role">@{r()}</span>}</Show>
        </div>
        <div class="verdict-refs">
          <Show when={canFix()}>
            <button
              type="button"
              class="compact-btn"
              onClick={() => {
                const refPart = props.messageId ? ` #${props.messageId}` : "";
                props.onFixFindings?.(
                  `@${coderName()} address the findings from${refPart}`.trim()
                );
              }}
            >
              Fix with @{coderName()}
            </button>
          </Show>
          <Show when={(props.refs ?? []).length > 0}>
            <For each={props.refs}>
              {(refId) => (
                <button
                  type="button"
                  class="id-btn"
                  title={`Cite #${refId}`}
                  onClick={() => props.onCiteId?.(refId)}
                >
                  #{refId}
                </button>
              )}
            </For>
          </Show>
        </div>
      </div>

      <Show when={hasDetails()}>
        <Show
          when={!props.compact}
          fallback={
            <details class="verdict-details">
              <summary>Verdict details</summary>
              <Body />
            </details>
          }
        >
          <Body />
        </Show>
      </Show>
    </div>
  );
}

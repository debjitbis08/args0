import { createEffect, createSignal, For, onMount, Show } from "solid-js";
import MarkdownView from "./MarkdownView";
import VerdictCard from "./VerdictCard";
import type {
  Conversation,
  LedgerCounts,
  Message,
  SearchHit,
  WorkspaceProfile,
} from "../types";
import { resolveMessageDisplay } from "../utils/markdown";

type CategoryTab =
  | "all"
  | "record"
  | "verdicts"
  | "citation"
  | "knowledge"
  | "diffs";

export interface LedgerPromoteDraft {
  refs: number[];
  content: string;
  title?: string;
  token: number;
}

function renderHighlightedSnippet(snippet: string) {
  const parts = snippet.split(/(«[^»]*»)/g);
  return (
    <p class="ledger-snippet">
      <For each={parts}>
        {(part) =>
          part.startsWith("«") && part.endsWith("»") ? (
            <mark class="fts-mark">{part.slice(1, -1)}</mark>
          ) : (
            part
          )
        }
      </For>
    </p>
  );
}

export default function LedgerPanel(props: {
  profile?: WorkspaceProfile | null;
  activeConversationId: string;
  conversations: Conversation[];
  promoteDraft?: LedgerPromoteDraft | null;
  onClearPromoteDraft?: () => void;
  onCiteId: (id: number) => void;
  onInspectDiff: (messageId: number) => void;
}) {
  const isDev = () => props.profile === "dev";
  const [category, setCategory] = createSignal<CategoryTab>("all");
  const [query, setQuery] = createSignal("");
  const [verdictFilter, setVerdictFilter] = createSignal<string>("");
  const [tagFilter, setTagFilter] = createSignal<string>("");
  const [scope, setScope] = createSignal<"all" | "current">("all");
  const [hits, setHits] = createSignal<SearchHit[]>([]);
  const [counts, setCounts] = createSignal<LedgerCounts>({
    total: 0,
    records: 0,
    citations: 0,
    knowledge: 0,
    verdicts: 0,
    diffs: 0,
  });
  const [loading, setLoading] = createSignal(false);
  const [error, setError] = createSignal<string | null>(null);

  // Create / Edit form
  const [formOpen, setFormOpen] = createSignal(false);
  const [editingId, setEditingId] = createSignal<number | null>(null);
  const [formKind, setFormKind] = createSignal<"record" | "citation" | "knowledge">(
    "record"
  );
  const [formTitle, setFormTitle] = createSignal("");
  const [formTags, setFormTags] = createSignal("");
  const [formRefs, setFormRefs] = createSignal("");
  const [formContent, setFormContent] = createSignal("");
  const [citAuthors, setCitAuthors] = createSignal("");
  const [citYear, setCitYear] = createSignal("");
  const [citVenue, setCitVenue] = createSignal("");
  const [citUrl, setCitUrl] = createSignal("");
  const [saving, setSaving] = createSignal(false);
  const [confirmDeleteId, setConfirmDeleteId] = createSignal<number | null>(null);

  const fetchLedger = async () => {
    setLoading(true);
    setError(null);
    try {
      const params = new URLSearchParams();
      if (query().trim()) params.set("q", query().trim());
      if (scope() === "current") {
        params.set("conversation_id", props.activeConversationId);
      }
      const cat = category();
      if (cat === "record" || cat === "citation" || cat === "knowledge") {
        params.set("kind", cat);
      } else if (cat === "verdicts") {
        params.set("verdict", verdictFilter() || "any");
      } else if (cat === "diffs") {
        params.set("has_diff", "true");
      }
      if (cat !== "verdicts" && verdictFilter()) {
        params.set("verdict", verdictFilter());
      }
      if (tagFilter().trim()) {
        params.set("tag", tagFilter().trim());
      }

      const res = await fetch(`/api/ledger?${params.toString()}`);
      if (!res.ok) {
        setError((await res.text()) || `HTTP ${res.status}`);
        return;
      }
      const data = await res.json();
      setHits(data.hits ?? []);
      if (data.counts) setCounts(data.counts);
    } finally {
      setLoading(false);
    }
  };

  onMount(() => {
    void fetchLedger();
  });

  createEffect(() => {
    const draft = props.promoteDraft;
    if (!draft) return;
    setEditingId(null);
    setFormKind("record");
    setFormTitle(draft.title ?? "");
    setFormTags("");
    setFormRefs(draft.refs.map((r) => `#${r}`).join(", "));
    setFormContent(draft.content);
    setCitAuthors("");
    setCitYear("");
    setCitVenue("");
    setCitUrl("");
    setFormOpen(true);
  });

  const openNewForm = () => {
    setEditingId(null);
    setFormKind("record");
    setFormTitle("");
    setFormTags("");
    setFormRefs("");
    setFormContent("");
    setCitAuthors("");
    setCitYear("");
    setCitVenue("");
    setCitUrl("");
    setFormOpen(true);
  };

  const openEditForm = (m: Message) => {
    setEditingId(m.id);
    setFormKind(
      m.kind === "citation" || m.kind === "knowledge" ? m.kind : "record"
    );
    setFormTitle(typeof m.meta?.title === "string" ? m.meta.title : "");
    setFormTags(
      Array.isArray(m.meta?.tags) ? (m.meta.tags as string[]).join(", ") : ""
    );
    setFormRefs(m.refs.map((r) => `#${r}`).join(", "));
    setFormContent(m.content);
    setCitAuthors(typeof m.meta?.authors === "string" ? m.meta.authors : "");
    setCitYear(
      m.meta?.year !== undefined && m.meta?.year !== null
        ? String(m.meta.year)
        : ""
    );
    setCitVenue(typeof m.meta?.venue === "string" ? m.meta.venue : "");
    setCitUrl(typeof m.meta?.url === "string" ? m.meta.url : "");
    setFormOpen(true);
  };

  const parseRefsInput = (raw: string): number[] => {
    const out: number[] = [];
    for (const part of raw.split(/[\s,]+/)) {
      const cleaned = part.trim().replace(/^#/, "");
      if (!cleaned) continue;
      const n = Number(cleaned);
      if (Number.isInteger(n) && n > 0 && !out.includes(n)) {
        out.push(n);
      }
    }
    return out;
  };

  const parseTagsInput = (raw: string): string[] =>
    raw
      .split(",")
      .map((s) => s.trim())
      .filter(Boolean);

  const saveForm = async (e: Event) => {
    e.preventDefault();
    if (!formContent().trim()) return;
    setSaving(true);
    setError(null);
    try {
      const meta: Record<string, unknown> = {};
      if (formKind() === "citation") {
        if (citAuthors().trim()) meta.authors = citAuthors().trim();
        if (citYear().trim()) meta.year = citYear().trim();
        if (citVenue().trim()) meta.venue = citVenue().trim();
        if (citUrl().trim()) meta.url = citUrl().trim();
      }
      const payload = {
        conversation_id: props.activeConversationId,
        kind: formKind(),
        title: formTitle().trim() || null,
        tags: parseTagsInput(formTags()),
        refs: parseRefsInput(formRefs()),
        content: formContent().trim(),
        meta,
      };

      const editId = editingId();
      const res = await fetch(
        editId !== null ? `/api/ledger/${editId}` : "/api/ledger",
        {
          method: editId !== null ? "PUT" : "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify(payload),
        }
      );
      if (!res.ok) {
        setError((await res.text()) || `HTTP ${res.status}`);
        return;
      }
      setFormOpen(false);
      setEditingId(null);
      props.onClearPromoteDraft?.();
      await fetchLedger();
    } finally {
      setSaving(false);
    }
  };

  const deleteEntry = async (id: number) => {
    const res = await fetch(`/api/ledger/${id}`, { method: "DELETE" });
    if (res.ok) {
      setConfirmDeleteId(null);
      await fetchLedger();
    }
  };

  const msgTags = (m: Message): string[] =>
    Array.isArray(m.meta?.tags) ? (m.meta.tags as string[]) : [];

  const msgStr = (m: Message, key: string): string | null =>
    typeof m.meta?.[key] === "string" ? (m.meta[key] as string) : null;

  const isEditableLedgerKind = (kind: string) =>
    kind === "record" || kind === "citation" || kind === "knowledge";

  return (
    <section class="panel ledger-panel">
      <div class="review-topbar">
        <h3>
          {isDev() ? "Engineering Ledger (FTS5)" : "Research Ledger (FTS5)"}
        </h3>
        <div class="role-top-btns">
          <button
            type="button"
            class="primary compact-btn"
            onClick={() => {
              if (formOpen()) {
                setFormOpen(false);
                props.onClearPromoteDraft?.();
              } else {
                openNewForm();
              }
            }}
          >
            {formOpen() ? "Close Editor" : "+ New Entry"}
          </button>
          <button
            type="button"
            class="secondary compact-btn"
            onClick={() => void fetchLedger()}
          >
            Refresh
          </button>
        </div>
      </div>

      {/* Category tabs */}
      <div class="ledger-tabs">
        <For
          each={
            (isDev()
              ? [
                  ["all", `All (${counts().total})`],
                  ["record", `Decisions / ADRs (${counts().records})`],
                  ["verdicts", `Reviews (${counts().verdicts})`],
                  ["citation", `References (${counts().citations})`],
                  ["knowledge", `Specs & Notes (${counts().knowledge})`],
                  ["diffs", `Diffs (${counts().diffs})`],
                ]
              : [
                  ["all", `All (${counts().total})`],
                  ["record", `Records (${counts().records})`],
                  ["verdicts", `Verdicts (${counts().verdicts})`],
                  ["citation", `Citations (${counts().citations})`],
                  ["knowledge", `Knowledge (${counts().knowledge})`],
                  ["diffs", `Diffs (${counts().diffs})`],
                ]) as readonly (readonly [CategoryTab, string])[]
          }
        >
          {([key, label]) => (
            <button
              type="button"
              class={`chip-btn ${category() === key ? "active-chip" : ""}`}
              onClick={() => {
                setCategory(key);
                void fetchLedger();
              }}
            >
              {label}
            </button>
          )}
        </For>
      </div>

      {/* Search & filters */}
      <form
        class="ledger-search-bar"
        onSubmit={(e) => {
          e.preventDefault();
          void fetchLedger();
        }}
      >
        <input
          type="search"
          placeholder={
            isDev()
              ? "Search ADRs, specs, reviews, references, #IDs..."
              : "Search records, verdicts, citations, #IDs..."
          }
          value={query()}
          onInput={(e) => setQuery(e.currentTarget.value)}
        />
        <select
          class="inspector-select"
          value={verdictFilter()}
          onChange={(e) => {
            setVerdictFilter(e.currentTarget.value);
            void fetchLedger();
          }}
        >
          <Show
            when={isDev()}
            fallback={
              <>
                <option value="">All verdicts</option>
                <option value="confirmed">Confirmed</option>
                <option value="artifact">Artifact</option>
                <option value="needs-this-null">Needs This Null</option>
                <option value="inconclusive">Inconclusive</option>
              </>
            }
          >
            <option value="">All reviews</option>
            <option value="approve">Approved</option>
            <option value="request-changes">Request Changes</option>
            <option value="needs-tests">Needs Tests</option>
            <option value="comment">Comment</option>
          </Show>
        </select>
        <select
          class="inspector-select"
          value={scope()}
          onChange={(e) => {
            setScope(e.currentTarget.value as "all" | "current");
            void fetchLedger();
          }}
        >
          <option value="all">All threads</option>
          <option value="current">Current thread</option>
        </select>
        <button type="submit" class="primary compact-btn">
          Search
        </button>
      </form>

      <Show when={tagFilter()}>
        <div class="ledger-active-filter">
          <span class="pill">tag: {tagFilter()}</span>
          <button
            type="button"
            class="link-btn"
            onClick={() => {
              setTagFilter("");
              void fetchLedger();
            }}
          >
            Clear tag
          </button>
        </div>
      </Show>

      <Show when={error()}>{(err) => <div class="banner-err">{err()}</div>}</Show>

      {/* Create / Edit Form */}
      <Show when={formOpen()}>
        <form class="card ledger-form" onSubmit={saveForm}>
          <div class="review-topbar">
            <strong>
              {editingId() !== null
                ? `Edit Entry #${editingId()}`
                : isDev()
                  ? "New Engineering Ledger Entry"
                  : "New Research Ledger Entry"}
            </strong>
          </div>
          <div class="field-grid">
            <label class="field">
              <span>Kind</span>
              <select
                value={formKind()}
                onChange={(e) =>
                  setFormKind(
                    e.currentTarget.value as "record" | "citation" | "knowledge"
                  )
                }
              >
                <option value="record">
                  {isDev() ? "Decision / ADR" : "Record"}
                </option>
                <option value="citation">
                  {isDev() ? "Reference" : "Citation"}
                </option>
                <option value="knowledge">
                  {isDev() ? "Spec / Runbook" : "Knowledge"}
                </option>
              </select>
            </label>
            <label class="field">
              <span>Title</span>
              <input
                type="text"
                value={formTitle()}
                onInput={(e) => setFormTitle(e.currentTarget.value)}
                placeholder="Short summary title"
              />
            </label>
            <label class="field">
              <span>Tags (comma-separated)</span>
              <input
                type="text"
                value={formTags()}
                onInput={(e) => setFormTags(e.currentTarget.value)}
                placeholder={
                  isDev() ? "api, auth, migration" : "sri, gate, baseline"
                }
              />
            </label>
            <label class="field">
              <span>Referenced #IDs</span>
              <input
                type="text"
                value={formRefs()}
                onInput={(e) => setFormRefs(e.currentTarget.value)}
                placeholder="#12, #14"
              />
            </label>
          </div>

          <Show when={formKind() === "citation"}>
            <Show
              when={!isDev()}
              fallback={
                <div class="field-grid">
                  <label class="field full-width">
                    <span>URL / Issue / RFC</span>
                    <input
                      type="text"
                      value={citUrl()}
                      onInput={(e) => setCitUrl(e.currentTarget.value)}
                      placeholder="https://github.com/org/repo/issues/42 or RFC link"
                    />
                  </label>
                </div>
              }
            >
              <div class="field-grid">
                <label class="field">
                  <span>Authors</span>
                  <input
                    type="text"
                    value={citAuthors()}
                    onInput={(e) => setCitAuthors(e.currentTarget.value)}
                    placeholder="Biswas et al."
                  />
                </label>
                <label class="field">
                  <span>Year</span>
                  <input
                    type="text"
                    value={citYear()}
                    onInput={(e) => setCitYear(e.currentTarget.value)}
                    placeholder="2026"
                  />
                </label>
                <label class="field">
                  <span>Venue</span>
                  <input
                    type="text"
                    value={citVenue()}
                    onInput={(e) => setCitVenue(e.currentTarget.value)}
                    placeholder="NeurIPS / arXiv"
                  />
                </label>
                <label class="field">
                  <span>URL / DOI</span>
                  <input
                    type="text"
                    value={citUrl()}
                    onInput={(e) => setCitUrl(e.currentTarget.value)}
                    placeholder="https://arxiv.org/abs/..."
                  />
                </label>
              </div>
            </Show>
          </Show>

          <label class="field full-width">
            <span>Content</span>
            <textarea
              rows={4}
              value={formContent()}
              onInput={(e) => setFormContent(e.currentTarget.value)}
              placeholder={
                isDev()
                  ? "Architecture decision, specification, runbook, or reference notes..."
                  : "Findings, hypothesis, takeaway, or citation notes..."
              }
            />
          </label>

          <div class="composer-actions">
            <button
              type="button"
              class="secondary"
              onClick={() => {
                setFormOpen(false);
                props.onClearPromoteDraft?.();
              }}
            >
              Cancel
            </button>
            <button type="submit" class="primary" disabled={saving()}>
              {saving() ? "Saving..." : editingId() !== null ? "Save" : "Create"}
            </button>
          </div>
        </form>
      </Show>

      <Show when={loading()}>
        <p class="muted">Searching ledger...</p>
      </Show>

      <Show
        when={hits().length > 0 || loading()}
        fallback={
          <p class="muted">
            No matching ledger items. Create a Record/Citation/Knowledge entry
            or dispatch an agent.
          </p>
        }
      >
        <div class="ledger-list">
          <For each={hits()}>
            {(hit) => {
              const m = hit.message;
              const title = msgStr(m, "title");
              const url = msgStr(m, "url");
              const authors = msgStr(m, "authors");
              const venue = msgStr(m, "venue");
              const year = m.meta?.year;
              const displayContent = resolveMessageDisplay(m).content;

              return (
                <article class={`card ledger-card kind-${m.kind}`}>
                  <div class="card-meta">
                    <button
                      type="button"
                      class="id-btn"
                      onClick={() => props.onCiteId(m.id)}
                    >
                      #{m.id}
                    </button>
                    <span class="kind">{m.kind}</span>
                    <Show when={m.role}>
                      <span class="role">@{m.role}</span>
                    </Show>
                    <Show when={title}>
                      <strong class="ledger-title">{title}</strong>
                    </Show>
                    <Show when={m.refs.length > 0}>
                      <span class="refs">
                        refs: {m.refs.map((r) => `#${r}`).join(" ")}
                      </span>
                    </Show>
                    <For each={msgTags(m)}>
                      {(t) => (
                        <button
                          type="button"
                          class="chip-btn"
                          onClick={() => {
                            setTagFilter(t);
                            void fetchLedger();
                          }}
                        >
                          #{t}
                        </button>
                      )}
                    </For>
                  </div>

                  <Show when={authors || venue || year || url}>
                    <div class="citation-meta">
                      <Show when={authors}>
                        <span class="pill muted">{authors}</span>
                      </Show>
                      <Show when={year !== undefined && year !== null}>
                        <span class="pill muted">{String(year)}</span>
                      </Show>
                      <Show when={venue}>
                        <span class="pill muted">{venue}</span>
                      </Show>
                      <Show
                        when={
                          url &&
                          (url.startsWith("https://") ||
                            url.startsWith("http://"))
                        }
                      >
                        <a
                          href={url!}
                          target="_blank"
                          rel="noopener noreferrer"
                          class="reg-link"
                        >
                          {url}
                        </a>
                      </Show>
                    </div>
                  </Show>

                  <Show when={hit.snippet}>
                    {(snip) => renderHighlightedSnippet(snip())}
                  </Show>

                  <Show when={m.verdict}>
                    {(v) => (
                      <VerdictCard
                        verdict={v()}
                        refs={m.refs}
                        onCiteId={props.onCiteId}
                      />
                    )}
                  </Show>

                  <Show when={displayContent.length > 0}>
                    <MarkdownView content={displayContent} breaks={true} />
                  </Show>

                  <div class="ledger-card-actions">
                    <button
                      type="button"
                      class="link-btn"
                      onClick={() => props.onCiteId(m.id)}
                    >
                      Cite #{m.id}
                    </button>
                    <Show when={m.diff_blob}>
                      <button
                        type="button"
                        class="link-btn"
                        onClick={() => props.onInspectDiff(m.id)}
                      >
                        Open Diff
                      </button>
                    </Show>
                    <Show when={isEditableLedgerKind(m.kind)}>
                      <button
                        type="button"
                        class="link-btn"
                        onClick={() => openEditForm(m)}
                      >
                        Edit
                      </button>
                      <Show
                        when={confirmDeleteId() === m.id}
                        fallback={
                          <button
                            type="button"
                            class="link-btn danger-link"
                            onClick={() => setConfirmDeleteId(m.id)}
                          >
                            Delete
                          </button>
                        }
                      >
                        <button
                          type="button"
                          class="danger-btn compact-btn"
                          onClick={() => void deleteEntry(m.id)}
                        >
                          Confirm Delete
                        </button>
                        <button
                          type="button"
                          class="link-btn"
                          onClick={() => setConfirmDeleteId(null)}
                        >
                          Cancel
                        </button>
                      </Show>
                    </Show>
                  </div>
                </article>
              );
            }}
          </For>
        </div>
      </Show>
    </section>
  );
}

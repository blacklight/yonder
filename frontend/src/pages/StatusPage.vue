<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from "vue";
import { useI18n } from "vue-i18n";
import { useRouter } from "vue-router";
import { request } from "@/api/client";
import { fetchRemoteContext, getStatusContext } from "@/api/statuses";
import {
  followThread,
  getThreadSubscription,
  unfollowThread,
  type ThreadSubscription,
} from "@/api/groups";
import type { Status } from "@/api/entities";
import StatusCard from "@/components/status/StatusCard.vue";
import StatusCardSkeleton from "@/components/status/StatusCardSkeleton.vue";
import Spinner from "@/components/ui/Spinner.vue";
import { ApiError } from "@/api/errors";
import { useAuthStore } from "@/stores/auth";
import { useStreamingStore } from "@/stores/streaming";
import {
  dropFromStatusList,
  patchStatus,
  statusMatchesId,
} from "@/utils/statusStream";
import { compareIds } from "@/utils/ids";
import { statusNoindex, useRobotsNoindex } from "@/utils/robots";

const props = defineProps<{ id: string }>();
const { t } = useI18n();
const router = useRouter();
const status = ref<Status | null>(null);
// A noindex author (or quoted/boosted noindex content) → robots
// noindex while this status is open.
useRobotsNoindex(() => statusNoindex(status.value));
const ancestors = ref<Status[]>([]);
const descendants = ref<Status[]>([]);
const error = ref<number | null>(null);
const fetchingRemote = ref(false);
const threadSubscription = ref<ThreadSubscription | null>(null);
const threadBusy = ref(false);
const threadError = ref<string | null>(null);
// Remote statuses already expanded this session — one fetch per id.
const remoteExpanded = new Set<string>();

// A remote status's thread may live mostly on the origin instance —
// the local context was ingested piecemeal. Lazily backfill it once:
// the endpoint walks the remote ancestors and replies collections,
// then the refreshed context replaces both lists wholesale.
async function expandRemoteContext(s: Status) {
  if (!auth.isLoggedIn || !s.account.acct.includes("@")) return;
  if (remoteExpanded.has(s.id)) return;
  remoteExpanded.add(s.id);
  fetchingRemote.value = true;
  try {
    await fetchRemoteContext(s.id);
    const ctx = await getStatusContext(s.id);
    // Navigation may have reused this component for another status
    // while the remote walk was in flight.
    if (status.value?.id !== s.id) return;
    ancestors.value = ctx.ancestors;
    descendants.value = ctx.descendants;
  } catch {
    // Remote context is best-effort — a dead or throttling remote
    // still leaves the local partial thread.
  } finally {
    fetchingRemote.value = false;
  }
}

// A delete from a thread card — or over the stream — drops it from
// the rendered lists; deleting the opened status leaves the page.
function dropRemoved(id: string) {
  if (status.value && statusMatchesId(status.value, id)) {
    void router.push({ name: "home" });
    return;
  }
  ancestors.value = dropFromStatusList(ancestors.value, id);
  descendants.value = dropFromStatusList(descendants.value, id);
}

// Mastodon/Songhive-style single threading: every descendant unfolds
// flat into the thread headed by its first-level ancestor — the reply
// that points directly at this status. Replies whose parent is
// missing (visibility-pruned) become heads of their own thread.
const threads = computed<Status[][]>(() => {
  const byId = new Map(descendants.value.map((s) => [s.id, s]));
  const headOf = (s: Status): Status => {
    let cur = s;
    const seen = new Set([cur.id]);
    while (cur.in_reply_to_id && cur.in_reply_to_id !== props.id) {
      const next = byId.get(cur.in_reply_to_id);
      if (!next || seen.has(next.id)) break;
      seen.add(next.id);
      cur = next;
    }
    return cur;
  };
  const groups = new Map<string, Status[]>();
  for (const s of descendants.value) {
    const head = headOf(s);
    const g = groups.get(head.id) ?? [];
    g.push(s);
    groups.set(head.id, g);
  }
  for (const g of groups.values()) {
    // The head opens the thread; the rest unfold chronologically.
    const head = g[0];
    g.sort((a, b) =>
      a.id === head.id ? -1 : b.id === head.id ? 1 : compareIds(a.id, b.id),
    );
  }
  return [...groups.values()];
});

let loadSeq = 0;

async function load() {
  const seq = ++loadSeq;
  const id = props.id;
  status.value = null;
  ancestors.value = [];
  descendants.value = [];
  error.value = null;
  threadSubscription.value = null;
  threadBusy.value = false;
  threadError.value = null;
  try {
    const [s, ctx] = await Promise.all([
      request<Status>({ path: `/statuses/${id}` }),
      getStatusContext(id),
    ]);
    // The component is reused across `/statuses/{id}` navigation — a
    // slower response for the previous id must never replace the newer
    // status or subscription state.
    if (seq !== loadSeq || props.id !== id) return;
    status.value = s;
    ancestors.value = ctx.ancestors;
    descendants.value = ctx.descendants;
    void expandRemoteContext(s);
    if (auth.isLoggedIn) {
      // `yonder.thread` is the immediate rendering state; the extension
      // endpoint then fills in `in_timeline` and the authoritative flags.
      // The inline entity carries no `in_timeline`, so the placeholder
      // below approximates it from `following` — it is never rendered,
      // and the endpoint read replaces it before it can matter.
      const inline = s.yonder?.thread;
      threadSubscription.value = inline
        ? {
            root_id: inline.root_id,
            following: inline.following,
            in_timeline: inline.following,
            notify: inline.notifying,
          }
        : null;
      try {
        const subscription = await getThreadSubscription(s.id);
        if (seq === loadSeq && props.id === id)
          threadSubscription.value = subscription;
      } catch {
        // The inline entity state remains usable when the extension read fails.
      }
    }
  } catch (e) {
    if (seq !== loadSeq || props.id !== id) return;
    error.value = e instanceof ApiError ? e.status : 500;
  }
}

const auth = useAuthStore();
const streaming = useStreamingStore();
let unsub: (() => void)[] = [];

async function toggleThreadFollow() {
  const s = status.value;
  if (!s || threadBusy.value) return;
  threadBusy.value = true;
  threadError.value = null;
  try {
    // A fresh follow enables notifications — the user asked to follow
    // the thread, and silent follows surface nowhere.
    const updated = threadSubscription.value?.following
      ? await unfollowThread(s.id)
      : await followThread(s.id, { in_timeline: true, notify: true });
    if (status.value?.id === s.id) threadSubscription.value = updated;
  } catch (e) {
    if (status.value?.id === s.id)
      threadError.value = e instanceof Error ? e.message : String(e);
  } finally {
    threadBusy.value = false;
  }
}

async function toggleThreadNotify() {
  const s = status.value;
  if (!s || threadBusy.value || !threadSubscription.value?.following) return;
  threadBusy.value = true;
  threadError.value = null;
  try {
    const updated = await followThread(s.id, {
      notify: !threadSubscription.value.notify,
    });
    if (status.value?.id === s.id) threadSubscription.value = updated;
  } catch (e) {
    if (status.value?.id === s.id)
      threadError.value = e instanceof Error ? e.message : String(e);
  } finally {
    threadBusy.value = false;
  }
}

function onStreamEvent(ev: { event: string; payload: unknown }) {
  if (ev.event === "delete") {
    dropRemoved(String(ev.payload));
    return;
  }
  // `update` is a fresh post (append replies); `status.update` is an
  // edit — it only ever replaces a row already on screen.
  const isEdit = ev.event === "status.update";
  if (ev.event !== "update" && !isEdit) return;
  const s = ev.payload as Status;
  if (status.value && statusMatchesId(status.value, s.id)) {
    status.value = patchStatus(status.value, s);
    return;
  }
  for (const list of [ancestors.value, descendants.value]) {
    const i = list.findIndex((x) => statusMatchesId(x, s.id));
    if (i !== -1) {
      list[i] = patchStatus(list[i], s);
      return;
    }
  }
  if (isEdit) return;
  // A reply landing anywhere inside the visible thread appends in
  // chronological order — covers own replies, remote replies and
  // remote edits pushed over the stream without a refresh.
  const known = new Set([
    status.value?.id,
    ...ancestors.value.map((x) => x.id),
    ...descendants.value.map((x) => x.id),
  ]);
  if (s.in_reply_to_id && known.has(s.in_reply_to_id)) {
    descendants.value = [...descendants.value, s].sort((a, b) =>
      compareIds(a.id, b.id),
    );
  }
}

// Clicking an ancestor/descendant card navigates to another
// `/statuses/{id}` — the component is reused, so the param change,
// not a remount, must trigger the refetch.
watch(() => props.id, load);

onMounted(() => {
  void load();
  unsub = [streaming.subscribe("public", onStreamEvent)];
  // The `user` stream is auth-scoped — only subscribe when signed in
  // (own posts and followers' posts land there).
  if (auth.isLoggedIn) unsub.push(streaming.subscribe("user", onStreamEvent));
});

onBeforeUnmount(() => unsub.forEach((f) => f()));
</script>

<template>
  <main class="page">
    <template v-if="status">
      <div class="timeline">
        <StatusCard
          v-for="s in ancestors"
          :key="s.id"
          :status="s"
          @removed="dropRemoved"
        />
        <!-- Deleting the opened status leaves the page — there is
             nothing left to show. -->
        <StatusCard
          :status="status"
          expanded
          @removed="() => router.push({ name: 'home' })"
        />
        <div
          v-if="auth.isLoggedIn"
          class="thread-follow"
          data-testid="thread-follow"
        >
          <button
            type="button"
            :disabled="threadBusy"
            @click="toggleThreadFollow"
          >
            {{
              threadSubscription?.following
                ? t("threads.following")
                : t("threads.follow")
            }}
          </button>
          <button
            type="button"
            :disabled="threadBusy || !threadSubscription?.following"
            :aria-pressed="threadSubscription?.notify ?? false"
            @click="toggleThreadNotify"
          >
            {{
              threadSubscription?.notify
                ? t("threads.subscribed")
                : t("threads.subscribe")
            }}
          </button>
          <p v-if="threadError" class="thread-follow__error" role="alert">
            {{ threadError }}
          </p>
        </div>
        <div v-if="fetchingRemote" class="remote-loading" role="status">
          <Spinner size="sm" aria-hidden="true" />
          <span class="remote-loading__text">
            {{ t("status.loadingRemoteContext") }}
          </span>
        </div>
        <div v-for="(thread, i) in threads" :key="i" class="thread">
          <StatusCard
            v-for="s in thread"
            :key="s.id"
            :status="s"
            @removed="dropRemoved"
          />
        </div>
      </div>
    </template>
    <p v-else-if="error === 404">{{ t("status.notFound") }}</p>
    <p v-else-if="error">{{ t("status.loadError") }}</p>
    <div
      v-else
      class="timeline"
      role="status"
      :aria-label="t('common.loading')"
    >
      <StatusCardSkeleton v-for="n in 2" :key="n" />
    </div>
  </main>
</template>

<style scoped>
.timeline {
  border: 1px solid var(--border);
  border-radius: var(--radius-md);
  overflow: hidden;
}
/* Remote-context backfill — an in-list row matching the status-card
   chrome (raised background, dim bottom border). The remote walk can
   take several seconds, so the bottom edge carries an indeterminate
   sweep on top of the wheel. */
.remote-loading {
  position: relative;
  display: flex;
  align-items: center;
  justify-content: center;
  gap: var(--space-3);
  padding: var(--space-4);
  background: var(--bg-raised);
  border-bottom: 1px solid var(--border-dim);
  color: var(--text-muted);
  font-size: var(--text-sm);
  overflow: hidden;
}
/* Indeterminate progress: a gradient segment sweeping the bottom
   edge. Global `prefers-reduced-motion` collapses the animation. */
.remote-loading::after {
  content: "";
  position: absolute;
  inset-inline: 0;
  bottom: 0;
  height: 2px;
  background: linear-gradient(90deg, transparent, var(--accent), transparent);
  animation: remote-loading-sweep 1.4s ease-in-out infinite;
}
@keyframes remote-loading-sweep {
  from {
    transform: translateX(-100%);
  }
  to {
    transform: translateX(100%);
  }
}
/* Mastodon-style thread connector: a vertical line runs from the
   thread head's avatar column down to the last member's; every member
   after the head indents one avatar-width beside the line. Flat —
   no recursive nesting, so deep threads stay readable on mobile. */
.thread {
  position: relative;
}
.thread::before {
  content: "";
  position: absolute;
  /* Far-left rail running under the head card through the group —
     matches Mastodon's connector placement, not the avatar column. */
  top: 0;
  bottom: 0;
  left: 0;
  width: 3px;
  background: var(--border);
}
.thread > :nth-child(n + 2) {
  margin-left: 1px;
}
/* A single-member thread has nothing to connect — no line. */
.thread:has(> :only-child)::before {
  display: none;
}

.thread-follow {
  display: flex;
  flex-wrap: wrap;
  gap: var(--space-2);
  padding: var(--space-3);
  background: var(--bg-raised);
  border-bottom: 1px solid var(--border-dim);
}
.thread-follow__error {
  flex-basis: 100%;
  margin: 0;
  color: var(--danger);
  font-size: var(--text-sm);
}
.thread-follow button {
  padding: var(--space-1) var(--space-3);
  border: 1px solid var(--border);
  border-radius: var(--radius-full);
  background: transparent;
  color: var(--text);
  cursor: pointer;
}
.thread-follow button[aria-pressed="true"] {
  border-color: var(--accent);
  color: var(--accent);
}
.thread-follow button:disabled {
  opacity: 0.5;
  cursor: default;
}
</style>

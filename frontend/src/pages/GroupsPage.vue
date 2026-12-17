<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from "vue";
import { useI18n } from "vue-i18n";
import { compactCount } from "@/utils/count";
import { useRouter } from "vue-router";
import {
  createGroup,
  listGroups,
  subscribedThreads,
  type GroupScope,
  type SubscribedThread,
} from "@/api/groups";
import {
  follow,
  getRelationships,
  subscribe,
  unfollow,
  unsubscribe,
} from "@/api/accounts";
import type { Account, Relationship } from "@/api/entities";
import { cursorMaxId } from "@/api/pagination";
import Avatar from "@/components/ui/Avatar.vue";
import Button from "@/components/ui/Button.vue";
import EmojiText from "@/components/ui/EmojiText.vue";
import Input from "@/components/ui/Input.vue";
import Modal from "@/components/ui/Modal.vue";
import Tabs from "@/components/ui/Tabs.vue";
import Spinner from "@/components/ui/Spinner.vue";
import { useAuthStore } from "@/stores/auth";
import { useInstanceStore } from "@/stores/instance";

const { t } = useI18n();
const router = useRouter();
const auth = useAuthStore();
const instance = useInstanceStore();

const tab = ref<"communities" | "threads">("communities");
const tabs = computed(
  () =>
    [
      { key: "communities", label: t("groups.tabs.communities") },
      { key: "threads", label: t("groups.tabs.threads") },
    ] as const,
);
const scope = ref<GroupScope>(auth.isLoggedIn ? "subscribed" : "all");
let initialScopeFallback = auth.isLoggedIn;
const scopes = computed(
  () =>
    [
      ...(auth.isLoggedIn
        ? [{ key: "subscribed", label: t("groups.filters.subscribed") }]
        : []),
      { key: "all", label: t("groups.filters.all") },
      { key: "local", label: t("groups.filters.local") },
      ...(auth.isLoggedIn
        ? [{ key: "mine", label: t("groups.filters.mine") }]
        : []),
    ] as { key: GroupScope; label: string }[],
);
const q = ref("");
const groups = ref<Account[]>([]);
const relationships = ref(new Map<string, Relationship>());
const loading = ref(false);
const loadError = ref<string | null>(null);
const nextCursor = ref<string | undefined>();
const actionBusy = ref<string | null>(null);
const threads = ref<SubscribedThread[]>([]);
const threadsCursor = ref<string | undefined>();
const threadsLoading = ref(false);
const threadsError = ref<string | null>(null);
const actionError = ref<string | null>(null);

async function loadRelationships(items: Account[]) {
  if (!auth.isLoggedIn || !items.length) return;
  try {
    const rels = await getRelationships(items.map((g) => g.id));
    const next = new Map(relationships.value);
    for (const rel of rels) next.set(rel.id, rel);
    relationships.value = next;
  } catch {
    // Membership/notify state is best-effort — the follow buttons still work.
  }
}

let groupsRequestSeq = 0;

async function loadGroups(more = false) {
  // Filter edits replace the listing even while an earlier page is in
  // flight; only the newest response may write it. Pagination remains
  // serialized through `loading`.
  if (more && (loading.value || !nextCursor.value)) return;
  const seq = ++groupsRequestSeq;
  loading.value = true;
  loadError.value = null;
  try {
    const page = await listGroups({
      scope: scope.value,
      include_requested: scope.value === "subscribed" ? true : undefined,
      q: q.value.trim() || undefined,
      max_id: more ? cursorMaxId(nextCursor.value) : undefined,
    });
    if (seq !== groupsRequestSeq) return;
    const fallbackToAll =
      initialScopeFallback &&
      !more &&
      scope.value === "subscribed" &&
      !q.value.trim() &&
      page.items.length === 0;
    if (!more) initialScopeFallback = false;
    if (fallbackToAll) {
      scope.value = "all";
      return;
    }
    groups.value = more ? [...groups.value, ...page.items] : page.items;
    nextCursor.value = page.next;
    await loadRelationships(page.items);
  } catch (e) {
    if (seq === groupsRequestSeq)
      loadError.value = e instanceof Error ? e.message : String(e);
  } finally {
    if (seq === groupsRequestSeq) loading.value = false;
  }
}

async function loadThreads(more = false) {
  if (
    !auth.isLoggedIn ||
    threadsLoading.value ||
    (more && !threadsCursor.value)
  )
    return;
  threadsLoading.value = true;
  threadsError.value = null;
  try {
    const page = await subscribedThreads({
      max_id: more ? cursorMaxId(threadsCursor.value) : undefined,
    });
    threads.value = more ? [...threads.value, ...page.items] : page.items;
    threadsCursor.value = page.next;
  } catch (e) {
    threadsError.value = e instanceof Error ? e.message : String(e);
  } finally {
    threadsLoading.value = false;
  }
}

function reload() {
  groups.value = [];
  nextCursor.value = undefined;
  void loadGroups();
}

function groupRoute(group: Account): string {
  return `/c/${encodeURIComponent(group.acct)}`;
}

function openGroup(group: Account) {
  void router.push(groupRoute(group));
}

async function toggleFollow(group: Account) {
  if (!auth.isLoggedIn) return void router.push({ name: "sign-in" });
  actionBusy.value = group.id;
  actionError.value = null;
  try {
    const rel = relationships.value.get(group.id);
    const next =
      rel?.following || rel?.requested
        ? await unfollow(group.id)
        : await follow(group.id);
    relationships.value.set(group.id, next);
    relationships.value = new Map(relationships.value);
  } catch (e) {
    actionError.value = e instanceof Error ? e.message : String(e);
  } finally {
    actionBusy.value = null;
  }
}

async function toggleNotify(group: Account) {
  if (!auth.isLoggedIn) return;
  actionBusy.value = `notify:${group.id}`;
  actionError.value = null;
  try {
    const rel = relationships.value.get(group.id);
    const next = rel?.subscribing
      ? await unsubscribe(group.id)
      : await subscribe(group.id);
    relationships.value.set(group.id, next);
    relationships.value = new Map(relationships.value);
  } catch (e) {
    actionError.value = e instanceof Error ? e.message : String(e);
  } finally {
    actionBusy.value = null;
  }
}

// Create dialog — validation mirrors `validate_username` on the backend.
const creating = ref(false);
const createBusy = ref(false);
const createError = ref<string | null>(null);
const form = ref({
  username: "",
  displayName: "",
  note: "",
  rules: "",
  locked: false,
  discoverable: true,
  postingPolicy: "anyone",
});
const usernameError = computed(() => {
  const value = form.value.username.trim();
  if (!value) return t("groups.create.usernameRequired");
  if (!/^[a-zA-Z0-9_]+$/.test(value)) return t("groups.create.usernameInvalid");
  return "";
});

function openCreate() {
  form.value = {
    username: "",
    displayName: "",
    note: "",
    rules: "",
    locked: false,
    discoverable: true,
    postingPolicy: "anyone",
  };
  createError.value = null;
  creating.value = true;
}

async function submitCreate() {
  if (usernameError.value) return;
  createBusy.value = true;
  createError.value = null;
  try {
    const group = await createGroup({
      username: form.value.username.trim(),
      display_name: form.value.displayName.trim() || undefined,
      note: form.value.note.trim() || undefined,
      rules: form.value.rules.trim() || undefined,
      locked: form.value.locked,
      discoverable: form.value.discoverable,
      posting_policy: form.value.postingPolicy as
        "anyone" | "members" | "moderators",
    });
    creating.value = false;
    void router.push(groupRoute(group));
  } catch (e) {
    createError.value = e instanceof Error ? e.message : String(e);
  } finally {
    createBusy.value = false;
  }
}

function threadTitle(row: SubscribedThread): string {
  const article = row.root.yonder?.article;
  if (article?.title) return article.title;
  // DOMParser parses inertly — unlike assigning to `innerHTML` on a
  // live element, no `<img onerror>`-style handlers can fire here.
  const doc = new DOMParser().parseFromString(row.root.content, "text/html");
  return doc.body.textContent?.trim() || t("groups.threads.untitled");
}

let searchReloadTimer: ReturnType<typeof setTimeout> | undefined;
watch(scope, () => {
  if (tab.value === "communities") reload();
});
watch(
  () => auth.isLoggedIn,
  (loggedIn) => {
    if (!loggedIn && (scope.value === "mine" || scope.value === "subscribed"))
      scope.value = "all";
  },
);
watch(q, () => {
  if (tab.value !== "communities") return;
  clearTimeout(searchReloadTimer);
  searchReloadTimer = setTimeout(reload, 250);
});
onBeforeUnmount(() => clearTimeout(searchReloadTimer));
watch(tab, (value) => {
  if (value === "communities" && !groups.value.length) void loadGroups();
  if (value === "threads" && !threads.value.length) void loadThreads();
});

onMounted(async () => {
  await instance.ensure();
  document.title = `${t("groups.title")} — ${instance.entity?.title ?? "Yonder"}`;
  void loadGroups();
});
</script>

<template>
  <main class="page groups-page">
    <header class="groups-page__head">
      <div>
        <h1>{{ t("groups.title") }}</h1>
        <p class="groups-page__hint">{{ t("groups.syntaxHint") }}</p>
      </div>
      <Button
        v-if="auth.isFull && instance.groupsEnabled"
        size="sm"
        data-testid="create-group"
        @click="openCreate"
      >
        {{ t("groups.create.open") }}
      </Button>
    </header>

    <Tabs v-model="tab" :items="tabs" :label="t('groups.tabs.label')" />

    <template v-if="tab === 'communities'">
      <div class="groups-page__toolbar">
        <Tabs
          v-model="scope"
          :items="scopes"
          :label="t('groups.filters.label')"
        />
        <Input
          v-model="q"
          class="groups-page__search"
          type="search"
          clearable
          :label="t('groups.search')"
          :placeholder="t('groups.searchPlaceholder')"
        />
      </div>
      <p v-if="loadError" class="groups-page__error" role="alert">
        {{ loadError }}
      </p>
      <p v-if="actionError" class="groups-page__error" role="alert">
        {{ actionError }}
      </p>
      <div
        v-if="loading && !groups.length"
        class="groups-page__loading"
        role="status"
      >
        <Spinner />
      </div>
      <p v-else-if="!groups.length" class="groups-page__empty">
        {{ t("groups.empty") }}
      </p>
      <div v-else class="group-grid">
        <article v-for="group in groups" :key="group.id" class="group-card">
          <button
            class="group-card__main"
            type="button"
            @click="openGroup(group)"
          >
            <Avatar
              :src="group.avatar"
              :name="group.display_name || group.acct"
            />
            <span class="group-card__names">
              <span class="group-card__display">
                <EmojiText
                  :text="group.display_name || group.username"
                  :emojis="group.emojis"
                />
              </span>
              <span class="group-card__acct">!{{ group.acct }}</span>
            </span>
          </button>
          <p class="group-card__stats">
            {{
              t("groups.members", {
                count: compactCount(group.followers_count ?? 0),
              })
            }}
          </p>
          <div class="group-card__actions">
            <Button
              size="sm"
              :variant="
                relationships.get(group.id)?.following ? 'secondary' : 'primary'
              "
              :loading="actionBusy === group.id"
              @click="toggleFollow(group)"
            >
              {{
                relationships.get(group.id)?.following
                  ? t("groups.unfollow")
                  : relationships.get(group.id)?.requested
                    ? t("groups.requested")
                    : t("groups.follow")
              }}
            </Button>
            <Button
              v-if="relationships.get(group.id)?.following"
              size="sm"
              variant="secondary"
              :loading="actionBusy === `notify:${group.id}`"
              @click="toggleNotify(group)"
            >
              {{
                relationships.get(group.id)?.subscribing
                  ? t("groups.notificationsOn")
                  : t("groups.notify")
              }}
            </Button>
          </div>
        </article>
      </div>
      <Button
        v-if="nextCursor"
        variant="secondary"
        :loading="loading"
        class="groups-page__more"
        @click="loadGroups(true)"
      >
        {{ t("common.loadMore") }}
      </Button>
    </template>

    <template v-else>
      <p class="groups-page__threads-help">{{ t("groups.threads.help") }}</p>
      <p v-if="!auth.isLoggedIn" class="groups-page__empty">
        {{ t("groups.threads.signIn") }}
      </p>
      <template v-else>
        <p v-if="threadsError" class="groups-page__error" role="alert">
          {{ threadsError }}
        </p>
        <div v-if="threadsLoading && !threads.length" role="status">
          <Spinner />
        </div>
        <p
          v-else-if="!threads.length && !threadsError"
          class="groups-page__empty"
        >
          {{ t("groups.threads.empty") }}
        </p>
        <ul v-if="threads.length" class="thread-table">
          <li v-for="row in threads" :key="row.root_id" class="thread-row">
            <RouterLink
              :to="`/statuses/${row.root_id}`"
              class="thread-row__title"
            >
              {{ threadTitle(row) }}
            </RouterLink>
            <span class="thread-row__meta">
              <RouterLink v-if="row.group" :to="groupRoute(row.group)">
                !{{ row.group.acct }}
              </RouterLink>
              <span v-if="row.notify">{{ t("groups.threads.notify") }}</span>
              <span v-if="row.in_timeline">{{
                t("groups.threads.inTimeline")
              }}</span>
            </span>
          </li>
        </ul>
      </template>
      <Button
        v-if="threadsCursor"
        variant="secondary"
        :loading="threadsLoading"
        class="groups-page__more"
        @click="loadThreads(true)"
      >
        {{ t("common.loadMore") }}
      </Button>
    </template>

    <Modal
      v-if="creating"
      :title="t('groups.create.title')"
      @close="creating = false"
    >
      <form class="group-create" @submit.prevent="submitCreate">
        <Input
          v-model="form.username"
          :label="t('groups.create.username')"
          :error="form.username ? usernameError : ''"
          required
          autocomplete="off"
        />
        <Input
          v-model="form.displayName"
          :label="t('groups.create.displayName')"
        />
        <label class="group-create__field">
          <span>{{ t("groups.create.bio") }}</span>
          <textarea v-model="form.note" rows="3" />
        </label>
        <label class="group-create__field">
          <span>{{ t("groups.create.rules") }}</span>
          <textarea v-model="form.rules" rows="4" />
        </label>
        <label class="group-create__check">
          <input v-model="form.locked" type="checkbox" />
          <span>{{ t("groups.create.locked") }}</span>
        </label>
        <label class="group-create__check">
          <input v-model="form.discoverable" type="checkbox" />
          <span>{{ t("groups.create.discoverable") }}</span>
        </label>
        <label class="group-create__field">
          <span>{{ t("groups.create.postingPolicy") }}</span>
          <select v-model="form.postingPolicy">
            <option value="anyone">{{ t("groups.policy.anyone") }}</option>
            <option value="members">{{ t("groups.policy.members") }}</option>
            <option value="moderators">
              {{ t("groups.policy.moderators") }}
            </option>
          </select>
        </label>
        <p v-if="createError" class="groups-page__error" role="alert">
          {{ createError }}
        </p>
      </form>
      <template #footer>
        <Button variant="secondary" @click="creating = false">{{
          t("common.cancel")
        }}</Button>
        <Button
          :loading="createBusy"
          :disabled="Boolean(usernameError)"
          @click="submitCreate"
        >
          {{ t("groups.create.submit") }}
        </Button>
      </template>
    </Modal>
  </main>
</template>

<style scoped>
.groups-page__head {
  display: flex;
  align-items: flex-start;
  justify-content: space-between;
  gap: var(--space-3);
}
.groups-page__head h1 {
  margin: 0;
}
.groups-page__hint,
.groups-page__threads-help,
.groups-page__empty {
  color: var(--text-muted);
}
.groups-page__toolbar {
  display: flex;
  flex-wrap: wrap;
  align-items: end;
  justify-content: space-between;
  gap: var(--space-3);
}
.groups-page__search {
  min-width: min(100%, 18rem);
}
.group-grid {
  display: grid;
  grid-template-columns: repeat(auto-fill, minmax(15rem, 1fr));
  gap: var(--space-3);
}
.group-card {
  border: 1px solid var(--border);
  border-radius: var(--radius-lg);
  padding: var(--space-3);
  background: var(--bg-raised);
}
.group-card__main {
  display: flex;
  width: 100%;
  align-items: center;
  gap: var(--space-3);
  border: 0;
  padding: 0;
  background: transparent;
  color: inherit;
  text-align: start;
  cursor: pointer;
}
.group-card__names {
  min-width: 0;
  display: flex;
  flex-direction: column;
}
.group-card__display {
  font-weight: 700;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.group-card__acct,
.group-card__stats {
  color: var(--text-muted);
  font-size: var(--text-sm);
}
.group-card__actions {
  display: flex;
  flex-wrap: wrap;
  gap: var(--space-2);
}
.groups-page__more {
  margin-top: var(--space-4);
}
.groups-page__error {
  color: var(--danger);
}
.thread-table {
  list-style: none;
  padding: 0;
  border: 1px solid var(--border);
  border-radius: var(--radius-md);
}
.thread-row {
  display: flex;
  justify-content: space-between;
  gap: var(--space-3);
  padding: var(--space-3);
  border-bottom: 1px solid var(--border);
}
.thread-row:last-child {
  border-bottom: 0;
}
.thread-row__title {
  font-weight: 600;
}
.thread-row__meta {
  display: flex;
  gap: var(--space-2);
  color: var(--text-muted);
  font-size: var(--text-sm);
  white-space: nowrap;
}
.group-create,
.group-create__field {
  display: flex;
  flex-direction: column;
  gap: var(--space-2);
}
.group-create {
  gap: var(--space-3);
}
.group-create__field span,
.group-create__check {
  font-size: var(--text-sm);
  font-weight: 600;
  color: var(--text-muted);
}
.group-create textarea,
.group-create select {
  padding: var(--space-2) var(--space-3);
  border: 1px solid var(--border);
  border-radius: var(--radius-md);
  background: var(--bg-raised);
  color: var(--text);
}
.group-create__check {
  display: flex;
  align-items: center;
  gap: var(--space-2);
}
</style>

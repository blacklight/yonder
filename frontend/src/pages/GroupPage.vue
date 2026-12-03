<script setup lang="ts">
import { computed, onMounted, ref, watch } from "vue";
import { useI18n } from "vue-i18n";
import { useRoute, useRouter } from "vue-router";
import {
  addGroupModerator,
  addGroupModeratorQuery,
  authorizeGroupFollowRequest,
  getGroup,
  groupFollowRequests,
  listGroupModerators,
  rejectGroupFollowRequest,
  removeGroupModerator,
  transferGroupOwnership,
  updateGroup,
  uploadGroupImage,
} from "@/api/groups";
import {
  follow,
  getRelationships,
  lookup,
  subscribe,
  unfollow,
  unsubscribe,
  accountStatuses,
} from "@/api/accounts";
import type { Account, Relationship, Status } from "@/api/entities";
import { ApiError } from "@/api/errors";
import { cursorMaxId } from "@/api/pagination";
import AccountPickInput from "@/components/ui/AccountPickInput.vue";
import Avatar from "@/components/ui/Avatar.vue";
import Button from "@/components/ui/Button.vue";
import EmojiText from "@/components/ui/EmojiText.vue";
import Input from "@/components/ui/Input.vue";
import Modal from "@/components/ui/Modal.vue";
import Spinner from "@/components/ui/Spinner.vue";
import StatusCard from "@/components/status/StatusCard.vue";
import { useAuthStore } from "@/stores/auth";
import { useComposeStore } from "@/stores/compose";
import { useInstanceStore } from "@/stores/instance";
import { useSearchStore } from "@/stores/search";
import { safeHttpUrl, sanitizeHtml } from "@/utils/sanitize";

// `forum` marks the numeric `/groups/{id}` route; `/c/…` renders the
// same forum surface, so the prop currently only documents the entry mode.
defineProps<{ forum?: boolean }>();

const { t } = useI18n();
const route = useRoute();
const router = useRouter();
const auth = useAuthStore();
const compose = useComposeStore();
const instance = useInstanceStore();
const searchStore = useSearchStore();

const group = ref<Account | null>(null);
const rel = ref<Relationship | null>(null);
const statuses = ref<Status[]>([]);
const state = ref<"loading" | "ok" | "not-found" | "error">("loading");
const nextCursor = ref<string | undefined>();
const statusesLoading = ref(false);
const statusesError = ref<string | null>(null);
const actionBusy = ref(false);
const actionError = ref<string | null>(null);
const settingsOpen = ref(false);
const settingsBusy = ref(false);
const settingsError = ref<string | null>(null);
const moderators = ref<Account[]>([]);
const requests = ref<Account[]>([]);
const newModerator = ref("");
const pickedModerator = ref<Account | null>(null);
const edit = ref({
  displayName: "",
  note: "",
  rules: "",
  locked: false,
  discoverable: true,
  postingPolicy: "anyone",
  downvotePolicy: "all",
});

const noteHtml = computed(() =>
  sanitizeHtml(group.value?.note ?? "", { emojis: group.value?.emojis }),
);
const headerUrl = computed(() => safeHttpUrl(group.value?.header));
const moderatorIds = computed(
  () => new Set(group.value?.yonder?.group?.moderators ?? []),
);
const isOwner = computed(
  () =>
    Boolean(group.value?.yonder?.group?.owner) &&
    auth.account?.id === group.value?.yonder?.group?.owner,
);
const canModerate = computed(
  () =>
    isOwner.value ||
    Boolean(auth.account && moderatorIds.value.has(auth.account.id)),
);
const canCreateThread = computed(() => {
  const g = group.value;
  if (!g || !auth.isFull) return false;
  if (canModerate.value) return true;
  const following = Boolean(rel.value?.following);
  if (g.locked && !following) return false;
  const policy = g.yonder?.group?.posting_policy;
  if (policy === "members") return following;
  if (policy === "moderators") return false;
  return true;
});

async function resolveGroup(): Promise<Account> {
  if (route.name === "group") return getGroup(String(route.params.id));
  const acct = String(route.params.acct ?? "");
  return lookup(acct.startsWith("!") ? acct.slice(1) : acct);
}

let statusesRequestSeq = 0;

async function loadStatuses(more = false) {
  const g = group.value;
  if (!g || (more && (statusesLoading.value || !nextCursor.value))) return;
  const seq = ++statusesRequestSeq;
  const groupId = g.id;
  statusesLoading.value = true;
  statusesError.value = null;
  try {
    const page = await accountStatuses(groupId, {
      exclude_replies: true,
      max_id: more ? cursorMaxId(nextCursor.value) : undefined,
    });
    if (seq !== statusesRequestSeq || group.value?.id !== groupId) return;
    statuses.value = more ? [...statuses.value, ...page.items] : page.items;
    nextCursor.value = page.next;
  } catch (e) {
    if (seq === statusesRequestSeq && group.value?.id === groupId)
      statusesError.value = e instanceof Error ? e.message : String(e);
  } finally {
    if (seq === statusesRequestSeq) statusesLoading.value = false;
  }
}

async function loadModerationData() {
  const g = group.value;
  if (!g || !canModerate.value) return;
  const groupId = g.id;
  try {
    const items = await listGroupModerators(groupId);
    if (group.value?.id === groupId) moderators.value = items;
  } catch {
    if (group.value?.id === groupId) moderators.value = [];
  }
  if (g.locked) {
    try {
      const items = (await groupFollowRequests(groupId)).items;
      if (group.value?.id === groupId) requests.value = items;
    } catch {
      if (group.value?.id === groupId) requests.value = [];
    }
  } else if (group.value?.id === groupId) requests.value = [];
}

let loadSeq = 0;

async function load() {
  const seq = ++loadSeq;
  state.value = "loading";
  group.value = null;
  rel.value = null;
  statuses.value = [];
  nextCursor.value = undefined;
  actionError.value = null;
  try {
    const g = await resolveGroup();
    if (seq !== loadSeq) return;
    if (!g.group) {
      state.value = "not-found";
      return;
    }
    group.value = g;
    state.value = "ok";
    document.title = `${g.display_name || g.username} (!${g.acct}) — ${instance.entity?.title ?? "Yonder"}`;
    if (auth.isLoggedIn) {
      try {
        const next = (await getRelationships([g.id]))[0] ?? null;
        if (seq === loadSeq) rel.value = next;
      } catch {
        if (seq === loadSeq) rel.value = null;
      }
    }
    await Promise.all([loadStatuses(), loadModerationData()]);
  } catch (e) {
    if (seq !== loadSeq) return;
    // A 404 (or a non-group actor, handled above) is genuinely "not
    // found"; network and 5xx failures are transient and get the
    // retry-capable error state instead.
    state.value =
      e instanceof ApiError && e.status === 404 ? "not-found" : "error";
  }
}

async function toggleFollow() {
  const g = group.value;
  if (!g) return;
  if (!auth.isLoggedIn) return void router.push({ name: "sign-in" });
  actionBusy.value = true;
  actionError.value = null;
  try {
    const next =
      rel.value?.following || rel.value?.requested
        ? await unfollow(g.id)
        : await follow(g.id);
    if (group.value?.id === g.id) rel.value = next;
  } catch (e) {
    if (group.value?.id === g.id)
      actionError.value = e instanceof Error ? e.message : String(e);
  } finally {
    actionBusy.value = false;
  }
}

async function toggleNotify() {
  const g = group.value;
  if (!g || !auth.isLoggedIn) return;
  actionBusy.value = true;
  actionError.value = null;
  try {
    const next = rel.value?.subscribing
      ? await unsubscribe(g.id)
      : await subscribe(g.id);
    if (group.value?.id === g.id) rel.value = next;
  } catch (e) {
    if (group.value?.id === g.id)
      actionError.value = e instanceof Error ? e.message : String(e);
  } finally {
    actionBusy.value = false;
  }
}

function newThread() {
  const g = group.value;
  if (!g) return;
  compose.openGroup({ id: g.id, acct: g.acct });
  void router.push({ name: "compose" });
}

function openSettings() {
  const g = group.value;
  if (!g) return;
  edit.value = {
    displayName: g.display_name || "",
    note: g.yonder?.group?.note ?? "",
    rules: g.yonder?.group?.rules ?? "",
    locked: Boolean(g.locked),
    discoverable: Boolean(g.discoverable),
    postingPolicy: g.yonder?.group?.posting_policy ?? "anyone",
    downvotePolicy: g.yonder?.group?.downvote_policy ?? "all",
  };
  settingsError.value = null;
  settingsOpen.value = true;
  void loadModerationData();
}

async function saveSettings() {
  const g = group.value;
  if (!g) return;
  settingsBusy.value = true;
  settingsError.value = null;
  try {
    group.value = await updateGroup(g.id, {
      display_name: edit.value.displayName,
      note: edit.value.note,
      rules: edit.value.rules,
      locked: edit.value.locked,
      discoverable: edit.value.discoverable,
      posting_policy: edit.value.postingPolicy as
        "anyone" | "members" | "moderators",
      downvote_policy: edit.value.downvotePolicy as
        "all" | "local" | "subscribed" | "disabled",
    });
    settingsOpen.value = false;
  } catch (e) {
    settingsError.value = e instanceof Error ? e.message : String(e);
  } finally {
    settingsBusy.value = false;
  }
}

async function uploadImage(kind: "avatar" | "header", event: Event) {
  const g = group.value;
  const file = (event.target as HTMLInputElement).files?.[0];
  if (!g || !file) return;
  try {
    group.value = await uploadGroupImage(g.id, kind, file);
  } catch (e) {
    settingsError.value = e instanceof Error ? e.message : String(e);
  }
  (event.target as HTMLInputElement).value = "";
}

async function addModerator() {
  const g = group.value;
  const raw = newModerator.value.trim();
  if (!g || !raw) return;
  try {
    const picked = pickedModerator.value;
    if (picked && raw.replace(/^@+/, "") === picked.acct) {
      await addGroupModerator(g.id, picked.id);
    } else {
      // Free text — an acct or actor URL the server resolves (remote
      // actors are fetched when the search resolution gates hold).
      await addGroupModeratorQuery(g.id, raw);
    }
    newModerator.value = "";
    pickedModerator.value = null;
    searchStore.clearSuggestions();
    await loadModerationData();
  } catch (e) {
    settingsError.value = e instanceof Error ? e.message : String(e);
  }
}

async function removeModerator(account: Account) {
  const g = group.value;
  if (!g) return;
  try {
    await removeGroupModerator(g.id, account.id);
    await loadModerationData();
  } catch (e) {
    settingsError.value = e instanceof Error ? e.message : String(e);
  }
}

// Ownership transfer — the admin escape hatch for a group whose owner
// is remote (or otherwise not locally actionable), and the owner's own
// voluntary hand-off. Visible to admins even when they hold no
// moderator role, because that frozen state is exactly what the
// control exists to fix.
const transferOpen = ref(false);
const transferBusy = ref(false);
const transferError = ref<string | null>(null);
const transferText = ref("");
const transferPicked = ref<Account | null>(null);
const canTransfer = computed(
  () =>
    Boolean(group.value?.yonder?.group?.is_local) &&
    (auth.isAdmin || isOwner.value),
);

function openTransfer() {
  transferText.value = "";
  transferPicked.value = null;
  transferError.value = null;
  transferOpen.value = true;
}

async function submitTransfer() {
  const g = group.value;
  if (!g) return;
  transferBusy.value = true;
  transferError.value = null;
  try {
    let account = transferPicked.value;
    const handle = transferText.value.trim().replace(/^@+/, "");
    if (!account || handle !== account.acct) {
      // Free text — the target must be a local account, so a lookup
      // always resolves without remote fetching.
      account = handle ? await lookup(handle) : null;
    }
    if (!account) {
      transferError.value = t("groups.transfer.required");
      return;
    }
    await transferGroupOwnership(g.id, account.id);
    transferOpen.value = false;
    await load();
  } catch (e) {
    transferError.value = e instanceof Error ? e.message : String(e);
  } finally {
    transferBusy.value = false;
  }
}

async function decideRequest(account: Account, allow: boolean) {
  const g = group.value;
  if (!g) return;
  try {
    if (allow) await authorizeGroupFollowRequest(g.id, account.id);
    else await rejectGroupFollowRequest(g.id, account.id);
    requests.value = requests.value.filter((a) => a.id !== account.id);
  } catch (e) {
    settingsError.value = e instanceof Error ? e.message : String(e);
  }
}

watch(() => [route.params.acct, route.params.id], load);
onMounted(async () => {
  await instance.ensure();
  await load();
});
</script>

<template>
  <main class="page group-page">
    <template v-if="group">
      <header class="group-hero">
        <img
          v-if="headerUrl"
          :src="headerUrl"
          class="group-hero__header"
          alt=""
        />
        <div class="group-hero__row">
          <Avatar
            :src="group.avatar"
            :name="group.display_name || group.acct"
            size="lg"
          />
          <div class="group-hero__names">
            <h1>
              <EmojiText
                :text="group.display_name || group.username"
                :emojis="group.emojis"
              />
            </h1>
            <p class="group-hero__acct">!{{ group.acct }}</p>
          </div>
          <div class="group-hero__actions">
            <Button size="sm" :loading="actionBusy" @click="toggleFollow">
              {{
                rel?.following
                  ? t("groups.unfollow")
                  : rel?.requested
                    ? t("groups.requested")
                    : t("groups.follow")
              }}
            </Button>
            <Button
              v-if="rel?.following"
              size="sm"
              variant="secondary"
              @click="toggleNotify"
            >
              {{
                rel?.subscribing
                  ? t("groups.notificationsOn")
                  : t("groups.notify")
              }}
            </Button>
            <Button
              v-if="canCreateThread"
              size="sm"
              variant="secondary"
              @click="newThread"
            >
              {{ t("groups.newThread") }}
            </Button>
            <Button
              v-if="canModerate"
              size="sm"
              variant="secondary"
              @click="openSettings"
            >
              {{ t("groups.settings.open") }}
            </Button>
            <Button
              v-if="canTransfer"
              size="sm"
              variant="secondary"
              data-testid="transfer-ownership"
              @click="openTransfer"
            >
              {{ t("groups.transfer.open") }}
            </Button>
          </div>
        </div>
        <p v-if="actionError" class="group-page__error" role="alert">
          {{ actionError }}
        </p>
      </header>

      <section class="group-about">
        <!-- Backend-supplied account HTML, sanitized like profile bios. -->
        <!-- eslint-disable-next-line vue/no-v-html -- sanitized above -->
        <div v-if="noteHtml" class="group-about__note" v-html="noteHtml" />
        <p class="group-about__stats">
          {{ t("groups.members", { count: group.followers_count ?? 0 }) }} ·
          {{ t("groups.posts", { count: group.statuses_count ?? 0 }) }}
        </p>
      </section>

      <section class="group-forum" aria-labelledby="group-forum-title">
        <h2 id="group-forum-title">{{ t("groups.forum") }}</h2>
        <p v-if="statusesError" class="group-page__error" role="alert">
          {{ statusesError }}
        </p>
        <div v-if="statusesLoading && !statuses.length" role="status">
          <Spinner />
        </div>
        <p v-else-if="!statuses.length" class="group-page__empty">
          {{ t("groups.forumEmpty") }}
        </p>
        <div v-else class="group-forum__list">
          <StatusCard v-for="s in statuses" :key="s.id" :status="s" />
        </div>
        <Button
          v-if="nextCursor"
          variant="secondary"
          :loading="statusesLoading"
          @click="loadStatuses(true)"
        >
          {{ t("common.loadMore") }}
        </Button>
      </section>

      <Modal
        v-if="settingsOpen"
        :title="t('groups.settings.title')"
        @close="settingsOpen = false"
      >
        <form class="group-settings" @submit.prevent="saveSettings">
          <Input
            v-model="edit.displayName"
            :label="t('groups.create.displayName')"
          />
          <label class="group-settings__field">
            <span>{{ t("groups.create.bio") }}</span>
            <textarea v-model="edit.note" rows="3" />
          </label>
          <label class="group-settings__field">
            <span>{{ t("groups.create.rules") }}</span>
            <textarea v-model="edit.rules" rows="4" />
          </label>
          <label
            ><input v-model="edit.locked" type="checkbox" />
            {{ t("groups.create.locked") }}</label
          >
          <label
            ><input v-model="edit.discoverable" type="checkbox" />
            {{ t("groups.create.discoverable") }}</label
          >
          <label class="group-settings__field">
            <span>{{ t("groups.create.postingPolicy") }}</span>
            <select v-model="edit.postingPolicy">
              <option value="anyone">{{ t("groups.policy.anyone") }}</option>
              <option value="members">{{ t("groups.policy.members") }}</option>
              <option value="moderators">
                {{ t("groups.policy.moderators") }}
              </option>
            </select>
          </label>
          <label class="group-settings__field">
            <span>{{ t("groups.settings.downvotePolicy") }}</span>
            <select v-model="edit.downvotePolicy">
              <option value="all">{{ t("groups.downvotes.all") }}</option>
              <option value="local">{{ t("groups.downvotes.local") }}</option>
              <option value="subscribed">
                {{ t("groups.downvotes.subscribed") }}
              </option>
              <option value="disabled">
                {{ t("groups.downvotes.disabled") }}
              </option>
            </select>
          </label>
          <div v-if="isOwner" class="group-settings__images">
            <label
              >{{ t("groups.settings.avatar") }}
              <input
                type="file"
                accept="image/*"
                @change="uploadImage('avatar', $event)"
            /></label>
            <label
              >{{ t("groups.settings.header") }}
              <input
                type="file"
                accept="image/*"
                @change="uploadImage('header', $event)"
            /></label>
          </div>
          <p v-if="settingsError" class="group-page__error" role="alert">
            {{ settingsError }}
          </p>
        </form>

        <section v-if="isOwner" class="group-settings__panel">
          <h3>{{ t("groups.settings.moderators") }}</h3>
          <ul>
            <li v-for="mod in moderators" :key="mod.id">
              @{{ mod.acct }}
              <button type="button" @click="removeModerator(mod)">
                {{ t("groups.settings.remove") }}
              </button>
            </li>
          </ul>
          <div class="group-settings__addmod">
            <AccountPickInput
              v-model="newModerator"
              v-model:picked="pickedModerator"
              :exclude-ids="moderatorIds"
              :label="t('groups.settings.addModerator')"
              placeholder="@user@example.com or https://…"
              @keydown.enter="addModerator"
            />
            <Button size="sm" variant="secondary" @click="addModerator">{{
              t("groups.settings.add")
            }}</Button>
          </div>
        </section>

        <section v-if="requests.length" class="group-settings__panel">
          <h3>{{ t("groups.settings.followRequests") }}</h3>
          <ul>
            <li v-for="account in requests" :key="account.id">
              <span>@{{ account.acct }}</span>
              <button type="button" @click="decideRequest(account, true)">
                {{ t("groups.settings.authorize") }}
              </button>
              <button type="button" @click="decideRequest(account, false)">
                {{ t("groups.settings.reject") }}
              </button>
            </li>
          </ul>
        </section>

        <template #footer>
          <Button variant="secondary" @click="settingsOpen = false">{{
            t("common.cancel")
          }}</Button>
          <Button :loading="settingsBusy" @click="saveSettings">{{
            t("common.save")
          }}</Button>
        </template>
      </Modal>

      <Modal
        v-if="transferOpen"
        :title="t('groups.transfer.title')"
        @close="transferOpen = false"
      >
        <p class="group-transfer__help">{{ t("groups.transfer.help") }}</p>
        <AccountPickInput
          v-model="transferText"
          v-model:picked="transferPicked"
          :label="t('groups.transfer.newOwner')"
          placeholder="@user"
          @keydown.enter="submitTransfer"
        />
        <p v-if="transferError" class="group-page__error" role="alert">
          {{ transferError }}
        </p>
        <template #footer>
          <Button variant="secondary" @click="transferOpen = false">{{
            t("common.cancel")
          }}</Button>
          <Button :loading="transferBusy" @click="submitTransfer">{{
            t("groups.transfer.confirm")
          }}</Button>
        </template>
      </Modal>
    </template>
    <div v-else-if="state === 'loading'" role="status"><Spinner /></div>
    <div v-else-if="state === 'error'" class="group-page__load-error">
      <p class="group-page__error" role="alert">{{ t("groups.loadError") }}</p>
      <Button size="sm" variant="secondary" @click="load">
        {{ t("common.retry") }}
      </Button>
    </div>
    <p v-else>{{ t("groups.notFound") }}</p>
  </main>
</template>

<style scoped>
.group-hero {
  border: 1px solid var(--border);
  border-radius: var(--radius-lg);
  overflow: hidden;
  background: var(--bg-raised);
}
.group-hero__header {
  width: 100%;
  height: 10rem;
  object-fit: cover;
  display: block;
}
.group-hero__row {
  display: flex;
  align-items: center;
  gap: var(--space-3);
  padding: var(--space-3);
}
.group-hero__names {
  min-width: 0;
  flex: 1;
}
.group-hero__names h1 {
  margin: 0;
}
.group-hero__acct,
.group-about__stats,
.group-page__empty {
  color: var(--text-muted);
}
.group-hero__actions {
  display: flex;
  flex-wrap: wrap;
  gap: var(--space-2);
  justify-content: flex-end;
}
.group-about,
.group-forum {
  margin-top: var(--space-4);
}
.group-forum__list {
  border: 1px solid var(--border);
  border-radius: var(--radius-md);
  overflow: hidden;
}
.group-settings,
.group-settings__field {
  display: flex;
  flex-direction: column;
  gap: var(--space-2);
}
.group-settings {
  gap: var(--space-3);
}
.group-settings textarea,
.group-settings select {
  padding: var(--space-2) var(--space-3);
  border: 1px solid var(--border);
  border-radius: var(--radius-md);
  background: var(--bg-raised);
  color: var(--text);
}
.group-settings__panel {
  margin-top: var(--space-4);
  border-top: 1px solid var(--border);
  padding-top: var(--space-3);
}
.group-settings__panel li {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  margin: var(--space-2) 0;
}
.group-settings__addmod {
  display: flex;
  align-items: end;
  gap: var(--space-2);
}
.group-settings__images {
  display: grid;
  gap: var(--space-2);
  font-size: var(--text-sm);
}
.group-page__error {
  color: var(--danger);
}
.group-hero .group-page__error {
  margin: 0;
  padding: 0 var(--space-3) var(--space-3);
}
.group-page__load-error {
  display: flex;
  align-items: center;
  gap: var(--space-3);
}
.group-page__load-error p {
  margin: 0;
}

.group-settings__modsuggestion:hover {
  background: var(--bg-hover, var(--bg-sunken));
}
.group-settings__modsuggestion:focus {
  background: var(--accent-soft);
}
.group-transfer__help {
  margin: 0 0 var(--space-3);
  color: var(--text-muted);
  font-size: var(--text-sm);
}
</style>

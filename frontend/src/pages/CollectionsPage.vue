<script setup lang="ts">
import { computed, ref, watch } from "vue";
import { useI18n } from "vue-i18n";
import { useRoute, useRouter } from "vue-router";
import {
  createCollection,
  deleteCollection,
  followCollection,
  followRemoteCollection,
  getCollection,
  getRemoteCollection,
  listCollections,
  listCollectionStatuses,
  listRemoteCollectionStatuses,
  ownerFollowCollection,
  ownerUnfollowCollection,
  refreshRemoteCollection,
  removeCollectionStatus,
  unfollowCollection,
  unfollowRemoteCollection,
  updateCollection,
} from "@/api/collections";
import { ApiError } from "@/api/errors";
import type { Status } from "@/api/entities";
import type {
  Collection,
  CollectionSubscription,
  CollectionVisibility,
} from "@/api/entities";
import Button from "@/components/ui/Button.vue";
import Card from "@/components/ui/Card.vue";
import Input from "@/components/ui/Input.vue";
import Modal from "@/components/ui/Modal.vue";
import Tabs from "@/components/ui/Tabs.vue";
import StatusCard from "@/components/status/StatusCard.vue";
import StatusCardSkeleton from "@/components/status/StatusCardSkeleton.vue";
import { FontAwesomeIcon } from "@/icons";
import { useAuthStore } from "@/stores/auth";
import { formatRelativeDate } from "@/utils/relativeDate";

const { t } = useI18n();
const route = useRoute();
const router = useRouter();
const auth = useAuthStore();

const tab = ref<"mine" | "following">("mine");
const tabs = computed(
  () =>
    [
      { key: "mine", label: t("collections.mine") },
      { key: "following", label: t("collections.following") },
    ] as const,
);
const mine = ref<Collection[]>([]);
const following = ref<Collection[]>([]);
const listLoading = ref(false);
const listError = ref<string | null>(null);

const detail = ref<Collection | null>(null);
const detailLoading = ref(false);
const detailError = ref<string | null>(null);
const statuses = ref<Status[]>([]);
const statusesLoading = ref(false);
const statusesNext = ref<string | undefined>();
const actionError = ref<string | null>(null);
const actionBusy = ref(false);
const refreshing = ref(false);

const remoteUri = ref("");
const remoteTransport = ref<CollectionSubscription>("pull");
const remoteBusy = ref(false);
const remoteError = ref<string | null>(null);

const formOpen = ref(false);
const editing = ref<Collection | null>(null);
const form = ref({
  title: "",
  description: "",
  visibility: "private" as CollectionVisibility,
  sensitive: false,
});
const formBusy = ref(false);
const formError = ref<string | null>(null);
const formStatusIds = ref<string[]>([]);
const deleting = ref<Collection | null>(null);
// Detail/status responses are generation-guarded: moving between two
// collection permalinks must not let the slower request overwrite the newer one.
let detailGen = 0;

const VISIBILITIES: CollectionVisibility[] = [
  "private",
  "local",
  "followers_only",
  "public",
];
const VISIBILITY_ORDER: Record<CollectionVisibility, number> = {
  private: 0,
  followers_only: 1,
  local: 2,
  public: 3,
};

const detailId = computed(() =>
  route.name === "collection" ? String(route.params.id) : null,
);
const shownCollections = computed(() =>
  tab.value === "mine" ? mine.value : following.value,
);
const formWidening = computed(() => {
  const original = editing.value;
  if (!original || original.visibility === form.value.visibility) return false;
  const federated = (visibility: CollectionVisibility) =>
    visibility === "public" || visibility === "followers_only";
  const wasFederated = federated(original.visibility);
  const isFederated = federated(form.value.visibility);
  if (wasFederated !== isFederated) return isFederated;
  return (
    wasFederated &&
    VISIBILITY_ORDER[form.value.visibility] >
      VISIBILITY_ORDER[original.visibility]
  );
});

function message(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

function isOwner(collection: Collection): boolean {
  return (
    auth.account?.id === collection.account.id && collection.source === "local"
  );
}

function sourceLabel(collection: Collection): string {
  return collection.source === "local"
    ? t("collections.sourceLocal")
    : collection.source;
}

function cursor(url?: string) {
  if (!url) return undefined;
  return new URL(url, location.origin).searchParams.get("max_id") ?? undefined;
}

function replaceCollection(collection: Collection) {
  mine.value = mine.value.map((c) => (c.id === collection.id ? collection : c));
  if (collection.subscribed) {
    following.value = following.value.some((c) => c.id === collection.id)
      ? following.value.map((c) => (c.id === collection.id ? collection : c))
      : [collection, ...following.value];
  } else {
    following.value = following.value.filter((c) => c.id !== collection.id);
  }
  if (detail.value?.id === collection.id) detail.value = collection;
}

async function loadLists() {
  if (!auth.isLoggedIn) {
    mine.value = [];
    following.value = [];
    return;
  }
  listLoading.value = true;
  listError.value = null;
  try {
    const [own, subscribed] = await Promise.all([
      listCollections(),
      listCollections(true),
    ]);
    mine.value = own;
    following.value = subscribed;
  } catch (e) {
    listError.value = message(e);
  } finally {
    listLoading.value = false;
  }
}

async function loadDetail(id: string, gen: number) {
  detailLoading.value = true;
  detailError.value = null;
  detail.value = null;
  statuses.value = [];
  statusesNext.value = undefined;
  // A stale in-flight page from the previous detail no longer owns the
  // loading flag; its completion is discarded by the generation check.
  statusesLoading.value = false;
  try {
    const loaded = id.startsWith("remote:")
      ? await getRemoteCollection(id)
      : await getCollection(id);
    if (gen !== detailGen) return;
    detail.value = loaded;
    await loadStatuses(id, false, gen);
  } catch (e) {
    if (gen === detailGen) detailError.value = message(e);
  } finally {
    if (gen === detailGen) detailLoading.value = false;
  }
}

async function loadStatuses(
  id = detailId.value,
  more = false,
  gen = detailGen,
) {
  if (!id || statusesLoading.value) return;
  statusesLoading.value = true;
  actionError.value = null;
  try {
    const query = {
      max_id: more ? cursor(statusesNext.value) : undefined,
    };
    const page = id.startsWith("remote:")
      ? await listRemoteCollectionStatuses(id, query)
      : await listCollectionStatuses(id, query);
    if (gen !== detailGen) return;
    statuses.value = more ? [...statuses.value, ...page.items] : page.items;
    statusesNext.value = page.next;
  } catch (e) {
    if (gen === detailGen) actionError.value = message(e);
  } finally {
    if (gen === detailGen) statusesLoading.value = false;
  }
}

function openCreate() {
  editing.value = null;
  form.value = {
    title: "",
    description: "",
    visibility: "private",
    sensitive: false,
  };
  formError.value = null;
  formStatusIds.value = [];
  formOpen.value = true;
}

function openEdit(collection: Collection) {
  editing.value = collection;
  form.value = {
    title: collection.title,
    description: collection.description ?? "",
    visibility: collection.visibility,
    sensitive: collection.sensitive,
  };
  formError.value = null;
  formStatusIds.value = [];
  formOpen.value = true;
}

function conflictStatusIds(e: unknown): string[] {
  if (!(e instanceof ApiError) || e.status !== 409) return [];
  const body = e.body;
  if (!body || typeof body !== "object") return [];
  const ids = (body as { status_ids?: unknown }).status_ids;
  return Array.isArray(ids) ? ids.map(String) : [];
}

async function submitForm() {
  if (formBusy.value || !form.value.title.trim()) return;
  formBusy.value = true;
  formError.value = null;
  formStatusIds.value = [];
  const body = {
    title: form.value.title.trim(),
    description: form.value.description.trim(),
    visibility: form.value.visibility,
    sensitive: form.value.sensitive,
  };
  try {
    const saved = editing.value
      ? await updateCollection(editing.value.id, body)
      : await createCollection(body);
    if (editing.value) replaceCollection(saved);
    else mine.value = [saved, ...mine.value];
    formOpen.value = false;
  } catch (e) {
    formError.value = message(e);
    formStatusIds.value = conflictStatusIds(e);
  } finally {
    formBusy.value = false;
  }
}

async function confirmDelete() {
  const collection = deleting.value;
  deleting.value = null;
  if (!collection) return;
  actionError.value = null;
  try {
    await deleteCollection(collection.id);
    mine.value = mine.value.filter((c) => c.id !== collection.id);
    following.value = following.value.filter((c) => c.id !== collection.id);
    if (detail.value?.id === collection.id) {
      detail.value = null;
      await router.push("/collections");
    }
  } catch (e) {
    actionError.value = message(e);
  }
}

async function toggleTier(collection: Collection, tier: "yonder" | "actor") {
  if (actionBusy.value) return;
  actionBusy.value = true;
  actionError.value = null;
  try {
    const subscribed = collection.subscribed === tier;
    if (collection.source === "local") {
      if (tier === "yonder") {
        if (subscribed) await unfollowCollection(collection.id);
        else await followCollection(collection.id);
      } else if (subscribed) await ownerUnfollowCollection(collection.id);
      else await ownerFollowCollection(collection.id);
    } else if (collection.uri) {
      if (subscribed && collection.subscribed) {
        await unfollowRemoteCollection(collection.uri, collection.subscribed);
      } else {
        await followRemoteCollection(collection.uri, tier);
      }
    }
    replaceCollection({
      ...collection,
      subscribed: subscribed ? null : tier,
    });
  } catch (e) {
    actionError.value = message(e);
  } finally {
    actionBusy.value = false;
  }
}

async function toggleRemote(collection: Collection) {
  if (actionBusy.value || !collection.uri) return;
  actionBusy.value = true;
  actionError.value = null;
  try {
    if (collection.subscribed) {
      await unfollowRemoteCollection(collection.uri, collection.subscribed);
      replaceCollection({ ...collection, subscribed: null });
    } else {
      const updated = await followRemoteCollection(collection.uri, "pull");
      replaceCollection(updated);
    }
  } catch (e) {
    actionError.value = message(e);
  } finally {
    actionBusy.value = false;
  }
}

/** The card's single follow button unsubscribes the active transport, or
 * uses the natural default when unsubscribed (Tier A locally, pull remotely). */
async function toggleFollow(collection: Collection) {
  if (collection.subscribed) {
    if (collection.source === "local") {
      await toggleTier(
        collection,
        collection.subscribed === "actor" ? "actor" : "yonder",
      );
    } else {
      await toggleRemote(collection);
    }
  } else if (collection.source === "local") {
    await toggleTier(collection, "yonder");
  } else {
    await toggleRemote(collection);
  }
}

async function followRemote() {
  const uri = remoteUri.value.trim();
  if (!uri || remoteBusy.value) return;
  remoteBusy.value = true;
  remoteError.value = null;
  try {
    const collection = await followRemoteCollection(uri, remoteTransport.value);
    following.value = [
      collection,
      ...following.value.filter((c) => c.id !== collection.id),
    ];
    remoteUri.value = "";
  } catch (e) {
    remoteError.value = message(e);
  } finally {
    remoteBusy.value = false;
  }
}

async function refresh(collection: Collection) {
  if (!collection.uri || refreshing.value) return;
  refreshing.value = true;
  actionError.value = null;
  try {
    replaceCollection(await refreshRemoteCollection(collection.uri));
    if (detailId.value === collection.id) await loadStatuses(collection.id);
  } catch (e) {
    actionError.value = message(e);
  } finally {
    refreshing.value = false;
  }
}

async function removeItem(status: Status) {
  const collection = detail.value;
  if (!collection || actionBusy.value) return;
  actionBusy.value = true;
  actionError.value = null;
  try {
    await removeCollectionStatus(collection.id, status.id);
    statuses.value = statuses.value.filter((s) => s.id !== status.id);
    detail.value = {
      ...collection,
      items_count: Math.max(0, collection.items_count - 1),
    };
  } catch (e) {
    actionError.value = message(e);
  } finally {
    actionBusy.value = false;
  }
}

watch(
  detailId,
  (id) => {
    const gen = ++detailGen;
    detailLoading.value = false;
    statusesLoading.value = false;
    if (id) void loadDetail(id, gen);
    else {
      detail.value = null;
      detailError.value = null;
      void loadLists();
    }
  },
  { immediate: true },
);

// `/collections/:id` is a dynamic-title route: the collection name is
// known only after the detail fetch resolves.
watch(detail, (collection) => {
  if (!detailId.value) return;
  const app = t("app.name");
  document.title = collection ? `${collection.title} — ${app}` : app;
});
</script>

<template>
  <main class="page collections-page">
    <div class="page-head">
      <h1>
        {{
          detailId
            ? detail?.title || t("nav.collections")
            : t("nav.collections")
        }}
      </h1>
      <Button
        v-if="!detailId && auth.isLoggedIn"
        size="sm"
        data-testid="collection-create-open"
        @click="openCreate"
      >
        <FontAwesomeIcon icon="plus" />
        {{ t("collections.create") }}
      </Button>
    </div>

    <template v-if="detailId">
      <p v-if="detailLoading" class="collections-page__state" role="status">
        {{ t("common.loading") }}
      </p>
      <p v-else-if="detailError" class="collections-page__error" role="alert">
        {{ detailError }}
      </p>
      <template v-else-if="detail">
        <Card class="collections-page__detail-head">
          <div class="collection-card__meta">
            <span>{{ t(`collections.visibility.${detail.visibility}`) }}</span>
            <span>{{ t("collections.itemCount", detail.items_count) }}</span>
            <span>{{ sourceLabel(detail) }}</span>
          </div>
          <p v-if="detail.description" class="collection-card__description">
            {{ detail.description }}
          </p>
          <p
            v-if="detail.subscribed === 'pull' && detail.last_fetched_at"
            class="collection-card__fetched"
            data-testid="collection-last-fetched"
          >
            {{
              t("collections.lastUpdated", {
                time: formatRelativeDate(detail.last_fetched_at),
              })
            }}
          </p>
          <div class="collection-card__actions">
            <template v-if="isOwner(detail)">
              <Button size="sm" variant="secondary" @click="openEdit(detail)">
                {{ t("collections.edit") }}
              </Button>
              <Button size="sm" variant="danger" @click="deleting = detail">
                {{ t("common.delete") }}
              </Button>
            </template>
            <template v-else-if="auth.isLoggedIn">
              <Button
                size="sm"
                variant="secondary"
                :loading="actionBusy"
                @click="toggleFollow(detail)"
              >
                {{
                  detail.subscribed
                    ? t("collections.unfollow")
                    : t("collections.follow")
                }}
              </Button>
              <Button
                v-if="detail.source !== 'local' && detail.subscribed === 'pull'"
                size="sm"
                variant="secondary"
                :loading="refreshing"
                data-testid="collection-refresh"
                @click="refresh(detail)"
              >
                {{ t("collections.checkUpdates") }}
              </Button>
            </template>
          </div>
        </Card>
        <p v-if="actionError" class="collections-page__error" role="alert">
          {{ actionError }}
        </p>
        <div class="timeline" :aria-busy="statusesLoading || undefined">
          <div
            v-for="status in statuses"
            :key="status.id"
            class="collections-page__status"
          >
            <div
              v-if="detail && isOwner(detail)"
              class="collections-page__item-actions"
            >
              <Button
                size="sm"
                variant="secondary"
                :loading="actionBusy"
                @click="removeItem(status)"
              >
                {{ t("collections.removeItem") }}
              </Button>
            </div>
            <StatusCard
              :status="status"
              @removed="
                (id) => (statuses = statuses.filter((s) => s.id !== id))
              "
            />
          </div>
          <template v-if="statusesLoading">
            <StatusCardSkeleton v-for="n in 2" :key="`skel-${n}`" />
          </template>
          <p
            v-else-if="!statuses.length && !actionError"
            class="collections-page__state"
          >
            {{ t("collections.emptyItems") }}
          </p>
          <Button
            v-if="statusesNext"
            variant="secondary"
            :loading="statusesLoading"
            @click="loadStatuses(detailId, true)"
          >
            {{ t("common.loadMore") }}
          </Button>
        </div>
      </template>
    </template>

    <template v-else>
      <p v-if="!auth.isLoggedIn" class="collections-page__state">
        {{ t("collections.signIn") }}
      </p>
      <template v-else>
        <Tabs v-model="tab" :items="tabs" :label="t('collections.tabs')" />
        <form
          v-if="tab === 'following'"
          class="collections-page__remote"
          data-testid="remote-follow-form"
          @submit.prevent="followRemote"
        >
          <Input
            v-model="remoteUri"
            type="url"
            :label="t('collections.remoteUrl')"
            required
          />
          <label class="collections-page__field">
            <span>{{ t("collections.transport") }}</span>
            <select v-model="remoteTransport" class="collections-page__select">
              <option value="pull">{{ t("collections.transportPull") }}</option>
              <option value="actor">
                {{ t("collections.transportActor") }}
              </option>
              <option value="yonder">
                {{ t("collections.transportYonder") }}
              </option>
            </select>
          </label>
          <Button
            type="submit"
            :loading="remoteBusy"
            :disabled="!remoteUri.trim()"
          >
            {{ t("collections.followRemote") }}
          </Button>
        </form>
        <p v-if="remoteError" class="collections-page__error" role="alert">
          {{ remoteError }}
        </p>
        <p v-if="actionError" class="collections-page__error" role="alert">
          {{ actionError }}
        </p>
        <p v-if="listError" class="collections-page__error" role="alert">
          {{ listError }}
        </p>
        <p
          v-else-if="listLoading"
          class="collections-page__state"
          role="status"
        >
          {{ t("common.loading") }}
        </p>
        <p v-else-if="!shownCollections.length" class="collections-page__state">
          {{
            tab === "mine"
              ? t("collections.emptyMine")
              : t("collections.emptyFollowing")
          }}
        </p>
        <ul v-else class="collections-page__list" data-testid="collection-list">
          <li v-for="collection in shownCollections" :key="collection.id">
            <Card class="collection-card" data-testid="collection-card">
              <div class="collection-card__row">
                <router-link
                  :to="`/collections/${encodeURIComponent(collection.id)}`"
                  class="collection-card__title"
                >
                  {{ collection.title }}
                </router-link>
                <span class="collection-card__source">
                  {{ sourceLabel(collection) }}
                </span>
              </div>
              <div class="collection-card__meta">
                <span>
                  {{ t(`collections.visibility.${collection.visibility}`) }}
                </span>
                <span>
                  {{ t(`collections.curation.${collection.curation}`) }}
                </span>
                <span>
                  {{ t("collections.itemCount", collection.items_count) }}
                </span>
                <span v-if="collection.subscribed">
                  {{ t(`collections.subscribed.${collection.subscribed}`) }}
                </span>
              </div>
              <p
                v-if="collection.description"
                class="collection-card__description"
              >
                {{ collection.description }}
              </p>
              <p
                v-if="collection.subscribed === 'pull'"
                class="collection-card__fetched"
                data-testid="collection-last-fetched"
              >
                {{
                  collection.last_fetched_at
                    ? t("collections.lastUpdated", {
                        time: formatRelativeDate(collection.last_fetched_at),
                      })
                    : t("collections.neverUpdated")
                }}
              </p>
              <div class="collection-card__actions">
                <template v-if="isOwner(collection)">
                  <Button
                    size="sm"
                    variant="secondary"
                    @click="openEdit(collection)"
                  >
                    {{ t("collections.edit") }}
                  </Button>
                  <Button
                    size="sm"
                    variant="danger"
                    @click="deleting = collection"
                  >
                    {{ t("common.delete") }}
                  </Button>
                </template>
                <template v-else>
                  <Button
                    v-if="collection.source === 'local'"
                    size="sm"
                    variant="secondary"
                    :loading="actionBusy"
                    @click="toggleFollow(collection)"
                  >
                    {{
                      collection.subscribed
                        ? t("collections.unfollow")
                        : t("collections.follow")
                    }}
                  </Button>
                  <Button
                    v-else-if="collection.uri"
                    size="sm"
                    variant="secondary"
                    :loading="actionBusy"
                    @click="toggleFollow(collection)"
                  >
                    {{
                      collection.subscribed
                        ? t("collections.unfollow")
                        : t("collections.follow")
                    }}
                  </Button>
                </template>
                <Button
                  v-if="collection.subscribed === 'pull'"
                  size="sm"
                  variant="secondary"
                  :loading="refreshing"
                  data-testid="collection-refresh"
                  @click="refresh(collection)"
                >
                  {{ t("collections.checkUpdates") }}
                </Button>
              </div>
            </Card>
          </li>
        </ul>
      </template>
    </template>

    <Modal
      v-if="formOpen"
      :title="
        editing ? t('collections.editTitle') : t('collections.createTitle')
      "
      @close="formOpen = false"
    >
      <form
        class="collections-page__form"
        data-testid="collection-form"
        @submit.prevent="submitForm"
      >
        <Input
          v-model="form.title"
          :label="t('collections.titleLabel')"
          :maxlength="500"
          required
        />
        <Input
          v-model="form.description"
          :label="t('collections.descriptionLabel')"
        />
        <label class="collections-page__field">
          <span>{{ t("collections.visibilityLabel") }}</span>
          <select
            v-model="form.visibility"
            class="collections-page__select"
            data-testid="collection-visibility"
          >
            <option v-for="v in VISIBILITIES" :key="v" :value="v">
              {{ t(`collections.visibility.${v}`) }}
            </option>
          </select>
        </label>
        <label class="collections-page__sensitive">
          <input v-model="form.sensitive" type="checkbox" />
          {{ t("collections.sensitive") }}
        </label>
        <p
          v-if="formWidening"
          class="collections-page__note"
          data-testid="widening-note"
        >
          {{ t("collections.wideningNote") }}
        </p>
        <div
          v-if="formError"
          class="collections-page__error"
          role="alert"
          data-testid="collection-form-error"
        >
          <p>{{ formError }}</p>
          <ul v-if="formStatusIds.length" data-testid="collection-conflict-ids">
            <li v-for="id in formStatusIds" :key="id">
              <router-link :to="`/statuses/${encodeURIComponent(id)}`">
                {{ id }}
              </router-link>
            </li>
          </ul>
        </div>
        <div class="collections-page__form-actions">
          <Button variant="secondary" type="button" @click="formOpen = false">
            {{ t("ui.cancel") }}
          </Button>
          <Button
            type="submit"
            :loading="formBusy"
            :disabled="!form.title.trim()"
          >
            {{ t("common.save") }}
          </Button>
        </div>
      </form>
    </Modal>

    <Modal
      v-if="deleting"
      :title="t('collections.deleteTitle')"
      @close="deleting = null"
    >
      <p>{{ t("collections.deleteBody", { title: deleting.title }) }}</p>
      <template #footer>
        <Button variant="secondary" @click="deleting = null">
          {{ t("ui.cancel") }}
        </Button>
        <Button variant="danger" @click="confirmDelete">
          {{ t("common.confirm") }}
        </Button>
      </template>
    </Modal>
  </main>
</template>

<style scoped>
.page-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: var(--space-3);
  margin-bottom: var(--space-4);
}
.page-head h1 {
  margin: 0;
}
.collections-page__state {
  padding: var(--space-5) 0;
  text-align: center;
  color: var(--text-muted);
}
.collections-page__error {
  color: var(--danger);
}
.collections-page__note {
  margin: 0;
  padding: var(--space-2) var(--space-3);
  border-radius: var(--radius-md);
  background: var(--accent-soft);
  color: var(--text-secondary);
  font-size: var(--text-sm);
}
.collections-page__remote,
.collections-page__form {
  display: flex;
  flex-direction: column;
  gap: var(--space-3);
  margin-bottom: var(--space-4);
}
.collections-page__field {
  display: flex;
  flex-direction: column;
  gap: var(--space-1);
  font-size: var(--text-sm);
  font-weight: 600;
  color: var(--text-muted);
}
.collections-page__select {
  padding: var(--space-2) var(--space-3);
  border: 1px solid var(--border);
  border-radius: var(--radius-md);
  background: var(--bg-raised);
  color: var(--text);
}
.collections-page__sensitive {
  display: flex;
  align-items: center;
  gap: var(--space-2);
}
.collections-page__form-actions {
  display: flex;
  justify-content: flex-end;
  gap: var(--space-2);
}
.collections-page__list {
  list-style: none;
  margin: 0;
  padding: 0;
  display: grid;
  gap: var(--space-3);
}
.collection-card__row {
  display: flex;
  align-items: baseline;
  justify-content: space-between;
  gap: var(--space-3);
}
.collection-card__title {
  min-width: 0;
  color: var(--text);
  font-weight: 700;
  text-decoration: none;
}
a.collection-card__title:hover {
  text-decoration: underline;
}
.collection-card__source,
.collection-card__meta,
.collection-card__fetched {
  color: var(--text-faint);
  font-size: var(--text-sm);
}
.collection-card__meta {
  display: flex;
  flex-wrap: wrap;
  gap: var(--space-3);
  margin-top: var(--space-1);
}
.collection-card__description {
  margin-bottom: 0;
}
.collection-card__fetched {
  margin: var(--space-2) 0 0;
}
.collection-card__actions {
  display: flex;
  flex-wrap: wrap;
  gap: var(--space-2);
  margin-top: var(--space-3);
}
.collections-page__detail-head {
  margin-bottom: var(--space-4);
}
.timeline {
  border: 1px solid var(--border);
  border-radius: var(--radius-lg);
}
.collections-page__status {
  position: relative;
}
.collections-page__item-actions {
  display: flex;
  justify-content: flex-end;
  margin-bottom: var(--space-1);
}
</style>

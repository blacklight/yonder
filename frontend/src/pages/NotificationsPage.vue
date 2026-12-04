<script setup lang="ts">
import { computed, nextTick, onMounted, onUnmounted, ref, watch } from "vue";
import { I18nT, useI18n } from "vue-i18n";
import {
  useNotificationsStore,
  notificationTypeKey,
  notificationIcon,
  FILTERS,
  type NotificationFilter,
} from "@/stores/notifications";
import { useAuthStore } from "@/stores/auth";
import {
  authorizeFollowRequest,
  rejectFollowRequest,
} from "@/api/followRequests";
import {
  authorizeGroupFollowRequest,
  listGroups,
  rejectGroupFollowRequest,
} from "@/api/groups";
import type { Account, Notification } from "@/api/entities";
import Avatar from "@/components/ui/Avatar.vue";
import EmojiText from "@/components/ui/EmojiText.vue";
import AccountRowSkeleton from "@/components/ui/AccountRowSkeleton.vue";
import Button from "@/components/ui/Button.vue";
import Spinner from "@/components/ui/Spinner.vue";
import Modal from "@/components/ui/Modal.vue";
import Tabs from "@/components/ui/Tabs.vue";
import Tooltip from "@/components/ui/Tooltip.vue";
import StatusCard from "@/components/status/StatusCard.vue";
import { FontAwesomeIcon } from "@/icons";
import { ApiError } from "@/api/errors";
import { formatAbsoluteDate, formatRelativeDate } from "@/utils/relativeDate";
import { useStatusEvents } from "@/composables/useStatusEvents";
import { useInfiniteScroll } from "@/composables/useInfiniteScroll";
import { patchStatus, statusMatchesId } from "@/utils/statusStream";

const { t } = useI18n();
const store = useNotificationsStore();
const auth = useAuthStore();
const confirming = ref(false);

const moderatesGroup = ref(false);
const followRequestsVisible = computed(
  () => auth.account?.locked === true || moderatesGroup.value,
);

// Statuses embedded in notifications stay live: an edit refreshes
// the row; a delete drops the notification that referenced it
// (there is nothing left to act on).
useStatusEvents({
  onStatus: (s) => {
    store.items = store.items.map((n) =>
      n.status ? { ...n, status: patchStatus(n.status, s) } : n,
    );
  },
  onDelete: (id) => {
    store.items = store.items.filter(
      (n) => !n.status || !statusMatchesId(n.status, id),
    );
  },
});

// Computed, not constant — `auth.isStaff`/`auth.account` can arrive
// after mount via `auth.restore()`, and the reports/follow-request
// tabs must appear when they do.
const tabs = computed(() =>
  (
    Object.keys(FILTERS).filter(
      (f) =>
        (f !== "reports" || auth.isStaff) &&
        (f !== "follow_requests" || followRequestsVisible.value),
    ) as NotificationFilter[]
  ).map((f) => ({ key: f, label: t(`notifications.filter.${f}`) })),
);
watch(followRequestsVisible, (visible) => {
  if (!visible && store.activeFilter === "follow_requests") {
    store.setFilter("all");
  }
});
const actionError = ref<string | null>(null);
const acting = ref<Set<string>>(new Set());
function displayName(a: Account | null): string {
  return a?.display_name || a?.acct || "";
}

function groupTargetLink(n: Notification): string | null {
  return (n.type === "group_follow" || n.type === "group_follow_request") &&
    n.target?.acct
    ? `/c/${encodeURIComponent(n.target.acct)}`
    : null;
}

function reportLink(n: Notification): string | null {
  return n.type === "admin.report" && n.report?.id
    ? `/moderation/reports/${n.report.id}`
    : null;
}

async function act(n: Notification, action: "authorize" | "reject") {
  if (acting.value.has(n.id)) return;
  actionError.value = null;
  acting.value = new Set(acting.value).add(n.id);
  try {
    if (!n.account) return;
    if (n.type === "group_follow_request") {
      if (!n.target) return;
      if (action === "authorize")
        await authorizeGroupFollowRequest(n.target.id, n.account.id);
      else await rejectGroupFollowRequest(n.target.id, n.account.id);
    } else if (action === "authorize")
      await authorizeFollowRequest(n.account.id);
    else await rejectFollowRequest(n.account.id);
  } catch (e) {
    // 404 = already handled elsewhere — still dismiss the row.
    if (!(e instanceof ApiError && e.status === 404)) {
      actionError.value = t("common.error");
      return;
    }
  } finally {
    const done = new Set(acting.value);
    done.delete(n.id);
    acting.value = done;
  }
  await store.dismiss(n.id);
}

async function clearAll() {
  confirming.value = false;
  await store.clear();
}

const markingAll = ref(false);

async function markAllRead() {
  if (markingAll.value) return;
  markingAll.value = true;
  actionError.value = null;
  try {
    await store.markAllRead();
  } catch {
    actionError.value = t("common.error");
  } finally {
    markingAll.value = false;
  }
}

// Infinite scroll — same sentinel semantics as the timelines. Older
// pages load as the bottom edge scrolls into view; the button below
// stays only as the no-IntersectionObserver fallback.
const { vInfinite, ioSupported } = useInfiniteScroll(
  () => Boolean(store.nextCursor) && !store.loading,
  () => store.fetchPage(),
);

const listEl = ref<HTMLElement | null>(null);
let observer: IntersectionObserver | null = null;
const pendingRead = new Set<string>();
let readTimer: ReturnType<typeof setTimeout> | null = null;

function flushRead() {
  readTimer = null;
  if (!pendingRead.size) return;
  const ids = [...pendingRead];
  pendingRead.clear();
  void store.markRead(ids);
}

/** Observe (or bulk-mark, without IO support) the unread rows. */
function observeRows() {
  const list = listEl.value;
  if (!list) return;
  const unread = new Set(store.items.filter((n) => !n.read).map((n) => n.id));
  if (observer) {
    for (const el of list.querySelectorAll<HTMLElement>("[data-notif-id]")) {
      if (unread.has(el.dataset.notifId ?? "")) observer.observe(el);
    }
  } else if (unread.size) {
    // Engines without IntersectionObserver treat the loaded list as
    // fully rendered.
    void store.markRead([...unread]);
  }
}

watch(
  () => store.items.length,
  async () => {
    await nextTick();
    observeRows();
  },
);

onMounted(() => {
  if ("IntersectionObserver" in window) {
    observer = new IntersectionObserver(
      (entries) => {
        for (const e of entries) {
          if (!e.isIntersecting) continue;
          const id = (e.target as HTMLElement).dataset.notifId;
          if (!id) continue;
          observer?.unobserve(e.target);
          pendingRead.add(id);
          readTimer ??= setTimeout(flushRead, 300);
        }
      },
      { threshold: 0.5 },
    );
  }
  void store.fetchPage(true);
  // Group follow requests are actionable by moderators even when their
  // personal account is unlocked. One row is enough to establish that
  // the viewer moderates at least one community.
  if (auth.token) {
    void listGroups({ scope: "mine", limit: 1 })
      .then((page) => {
        moderatesGroup.value = page.items.length > 0;
      })
      .catch(() => {});
  }
  // Rows may already be loaded (back-navigation) — the watcher only
  // fires on length changes, so seed the observation pass here.
  observeRows();
});

onUnmounted(() => {
  observer?.disconnect();
  if (readTimer) clearTimeout(readTimer);
});
</script>

<template>
  <main class="page">
    <h1>{{ t("nav.notifications") }}</h1>
    <Tabs
      :model-value="store.activeFilter"
      :items="tabs"
      :label="t('notifications.filters')"
      @update:model-value="store.setFilter"
    >
      <Button
        v-if="store.unread"
        variant="secondary"
        size="sm"
        :loading="markingAll"
        @click="markAllRead"
      >
        {{ t("notifications.markAllRead") }}
      </Button>
      <Button variant="secondary" size="sm" @click="confirming = true">
        {{ t("notifications.clear") }}
      </Button>
    </Tabs>
    <ul ref="listEl" class="notif-list" :aria-busy="store.loading || undefined">
      <li v-for="n in store.items" :key="n.id" class="notif" role="article">
        <div class="notif-head" :data-notif-id="n.id">
          <span
            v-if="!n.read"
            class="notif-dot"
            :aria-label="t('messages.unread')"
          />
          <FontAwesomeIcon
            :icon="notificationIcon(n)"
            class="notif-icon"
            fixed-width
            aria-hidden="true"
          />
          <router-link
            v-if="n.account"
            :to="`/@${n.account.acct}`"
            class="notif-avatar"
            ><Avatar
              :src="n.account.avatar"
              :name="displayName(n.account)"
              size="sm"
          /></router-link>
          <div class="notif-body">
            <p class="notif-label">
              <I18nT :keypath="notificationTypeKey(n)" tag="span">
                <template #name>
                  <router-link
                    v-if="n.account"
                    :to="`/@${n.account.acct}`"
                    class="notif-name"
                    ><EmojiText
                      :text="displayName(n.account)"
                      :emojis="n.account.emojis"
                  /></router-link>
                </template>
                <template #group>
                  <router-link
                    v-if="n.target && groupTargetLink(n)"
                    :to="groupTargetLink(n)!"
                    class="notif-name"
                    ><EmojiText
                      :text="displayName(n.target)"
                      :emojis="n.target.emojis"
                  /></router-link>
                  <span v-else />
                </template>
              </I18nT>
              <router-link
                v-if="n.type === 'move' && n.target"
                :to="`/@${n.target.acct}`"
                class="notif-when"
                >&nbsp;→ @{{ n.target.acct }}</router-link
              >
              <Tooltip :text="formatAbsoluteDate(n.created_at)">
                <router-link
                  v-if="n.status"
                  :to="`/statuses/${n.status.id}`"
                  class="notif-when"
                  >&nbsp;·
                  <time :datetime="n.created_at">{{
                    formatRelativeDate(n.created_at)
                  }}</time></router-link
                >
                <time v-else class="notif-when" :datetime="n.created_at"
                  >&nbsp;· {{ formatRelativeDate(n.created_at) }}</time
                >
              </Tooltip>
            </p>
            <p v-if="n.account" class="notif-acct">@{{ n.account.acct }}</p>
            <router-link
              v-if="reportLink(n)"
              :to="reportLink(n)!"
              class="notif-report"
              >{{ t("notifications.viewReport") }}</router-link
            >
          </div>
          <button
            class="dismiss"
            :aria-label="t('notifications.dismiss')"
            @click="store.dismiss(n.id)"
          >
            <FontAwesomeIcon icon="xmark" />
          </button>
        </div>
        <StatusCard v-if="n.status" :status="n.status" />
        <div
          v-if="
            (n.type === 'follow_request' ||
              n.type === 'group_follow_request') &&
            n.account
          "
          class="fr-actions"
        >
          <Button
            size="sm"
            :loading="acting.has(n.id)"
            @click="act(n, 'authorize')"
            >{{ t("notifications.accept") }}</Button
          >
          <Button
            size="sm"
            variant="secondary"
            :disabled="acting.has(n.id)"
            @click="act(n, 'reject')"
          >
            {{ t("notifications.reject") }}
          </Button>
        </div>
      </li>
      <li
        v-for="n in store.loading && !store.items.length ? 4 : 0"
        :key="`skel-${n}`"
        class="notif notif--skel"
      >
        <AccountRowSkeleton />
      </li>
    </ul>
    <div v-infinite class="notif-sentinel" aria-hidden="true" />
    <div v-if="store.loading && store.items.length" class="notif-loading-more">
      <Spinner />
    </div>
    <p
      v-else-if="!store.loading && !store.nextCursor && store.items.length"
      class="notif-end"
    >
      ·
    </p>
    <p v-if="actionError" role="alert">{{ actionError }}</p>
    <p v-if="!store.loading && !store.items.length">{{ t("lists.empty") }}</p>
    <p v-if="store.error" role="alert">{{ store.error }}</p>
    <!-- Manual fallback for engines without IntersectionObserver. -->
    <Button
      v-if="store.nextCursor && !ioSupported"
      :loading="store.loading"
      @click="store.fetchPage()"
    >
      {{ t("common.loadMore") }}
    </Button>
    <Modal
      v-if="confirming"
      :title="t('notifications.clearTitle')"
      @close="confirming = false"
    >
      <p>{{ t("notifications.clearBody") }}</p>
      <Button variant="danger" @click="clearAll">{{
        t("common.confirm")
      }}</Button>
    </Modal>
  </main>
</template>

<style scoped>
.notif-list {
  list-style: none;
  margin: 0;
  padding: 0;
}
.notif-sentinel {
  height: 1px;
}
.notif-loading-more {
  display: flex;
  justify-content: center;
  padding: var(--space-3) 0;
}
.notif-end {
  margin: 0;
  padding: var(--space-3) 0;
  text-align: center;
  color: var(--text-muted);
}
.notif {
  background: var(--bg-raised);
  margin-bottom: var(--space-3);
  padding: var(--space-3) var(--space-4);
  border: 1px solid var(--border);
  border-radius: var(--radius-md);
}
@media (max-width: 767px) {
  .notif-list {
    margin: 0 calc(var(--space-4) * -1);
  }
  .notif {
    margin-bottom: var(--space-2);
  }
}
/* The skeleton brings its own row padding — the card chrome stays. */
.notif--skel {
  padding: 0 var(--space-1);
}
.notif-head {
  display: flex;
  align-items: center;
  gap: var(--space-2);
}
.notif-icon {
  color: var(--accent-link);
  flex: none;
}
.notif-dot {
  flex: none;
  width: 0.5rem;
  height: 0.5rem;
  border-radius: var(--radius-full);
  background: var(--accent);
}
.notif-avatar {
  flex: none;
}
.notif-body {
  flex: 1;
  min-width: 0;
}
.notif-label {
  margin: 0;
  overflow-wrap: break-word;
}
.notif-name {
  color: var(--text);
  font-weight: 600;
  text-decoration: none;
}
.notif-name:hover {
  color: var(--accent-link);
}
.notif-when {
  color: var(--text-muted);
  font-size: var(--text-sm);
  text-decoration: none;
  white-space: nowrap;
}
a.notif-when:hover {
  text-decoration: underline;
}
.notif-acct {
  margin: 0;
  color: var(--text-muted);
  font-size: var(--text-sm);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.notif-report {
  font-size: var(--text-sm);
}
.dismiss {
  flex: none;
  background: none;
  border: 0;
  color: var(--text-muted);
  cursor: pointer;
  padding: var(--space-1);
  border-radius: var(--radius-sm);
}
.dismiss:hover {
  color: var(--text);
  background: var(--bg-hover, var(--bg));
}
.fr-actions {
  display: flex;
  gap: var(--space-2);
  margin-top: var(--space-2);
}
/* The embedded post keeps its own card chrome but drops the doubled
   padding/border the notification row already provides. */
.notif :deep(.status-card) {
  font-size: var(--text-sm);
  border: 1px solid var(--border);
  border-radius: var(--radius-md);
  margin-top: var(--space-2);
  padding: var(--space-2);
}
</style>

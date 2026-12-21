<script setup lang="ts">
import { computed, ref, watch } from "vue";
import { useI18n } from "vue-i18n";
import { compactCount, fullCount } from "@/utils/count";
import { useRoute, useRouter } from "vue-router";
import {
  blockAccount,
  follow,
  getAccount,
  getAccountLists,
  getRelationships,
  lookup,
  muteAccount,
  setNote,
  subscribe,
  unblockAccount,
  unmuteAccount,
  unsubscribe,
  accountStatuses,
  syncRemoteAccount,
} from "@/api/accounts";
import { blockDomain, unblockDomain } from "@/api/domains";
import { cursorOf, listEvents } from "@/api/events";
import { accountCollections } from "@/api/collections";
import { fileReport } from "@/api/reports";
import { adminAccountAction, setRole } from "@/api/admin";
import { reverseAdminAction } from "@/api/adminUsers";
import {
  addListMembers,
  createList,
  listLists,
  removeListMembers,
} from "@/api/lists";
import { ApiError } from "@/api/errors";
import type {
  Account,
  ListEntity,
  MediaAttachment,
  Relationship,
  Status,
} from "@/api/entities";
import type { Collection } from "@/api/entities";
import { sanitizeHtml, safeHttpUrl } from "@/utils/sanitize";
import { formatAbsoluteDate, formatMonthYear } from "@/utils/relativeDate";
import { useAuthStore } from "@/stores/auth";
import { useComposeStore } from "@/stores/compose";
import { useInstanceStore } from "@/stores/instance";
import { useToastsStore } from "@/stores/toasts";
import ActorHero from "@/components/ui/ActorHero.vue";
import Avatar from "@/components/ui/Avatar.vue";
import EmojiText from "@/components/ui/EmojiText.vue";
import Button from "@/components/ui/Button.vue";
import Skeleton from "@/components/ui/Skeleton.vue";
import Spinner from "@/components/ui/Spinner.vue";
import Input from "@/components/ui/Input.vue";
import Tabs from "@/components/ui/Tabs.vue";
import { FontAwesomeIcon } from "@/icons";
import Menu, { type MenuItem } from "@/components/ui/Menu.vue";
import Modal from "@/components/ui/Modal.vue";
import MediaModal from "@/components/status/MediaModal.vue";
import StatusCard from "@/components/status/StatusCard.vue";
import StatusCardSkeleton from "@/components/status/StatusCardSkeleton.vue";
import { useStatusEvents } from "@/composables/useStatusEvents";
import { useInfiniteScroll } from "@/composables/useInfiniteScroll";
import { dropFromStatusList, patchStatusList } from "@/utils/statusStream";
import { useRobotsNoindex } from "@/utils/robots";

const { t } = useI18n();
const route = useRoute();
const router = useRouter();
const auth = useAuthStore();
const compose = useComposeStore();
const instance = useInstanceStore();
const toasts = useToastsStore();

const account = ref<Account | null>(null);
// `indexable = false` → robots noindex while this profile is open.
useRobotsNoindex(() => Boolean(account.value?.noindex));
const rel = ref<Relationship | null>(null);
const state = ref<"loading" | "ok" | "not-found" | "sign-in" | "error">(
  "loading",
);
const actionError = ref<string | null>(null);
const actionBusy = ref(false);
const statuses = ref<Status[]>([]);
const statusesLoading = ref(false);
// The profile's pinned set — fetched once per account (the endpoint
// returns the capped list, no cursors) and refreshed when a card on
// this page pins/unpins. Renders on the posts tab only.
const pinnedStatuses = ref<Status[]>([]);
const nextCursor = ref<string | undefined>();
type ProfileTab = "posts" | "media" | "events" | "collections";
const tab = ref<ProfileTab>("posts");
// Visible collections of the displayed profile — the tab exists only
// when the feature is enabled and the API returned at least one card.
const profileCollections = ref<Collection[]>([]);
const collectionsLoading = ref(false);
const collectionsError = ref<string | null>(null);
let collectionsGen = 0;
const tabs = computed(() => {
  const items: { key: ProfileTab; label: string }[] = [
    { key: "posts", label: t("profile.posts") },
    { key: "media", label: t("profile.media") },
  ];
  // §16: the Events tab lists this account's upcoming events — only
  // when the instance exposes the events feature.
  if (instance.eventsEnabled) {
    items.push({ key: "events", label: t("profile.events") });
  }
  if (instance.collectionsEnabled && profileCollections.value.length) {
    items.push({ key: "collections", label: t("profile.collections") });
  }
  return items;
});
const showReplies = ref(false);
const showBoosts = ref(true);
const confirmAction = ref<MenuItem | null>(null);
const noteText = ref("");
const noteOpen = ref(false);
const noteSaving = ref(false);
const noteError = ref<string | null>(null);
const bio = computed(() =>
  sanitizeHtml(account.value?.note ?? "", {
    emojis: account.value?.emojis,
  }),
);
const headerUrl = computed(() => safeHttpUrl(account.value?.header));

const FIELD_EMAIL_RE = /^[^\s@]+@[^\s@]+\.[^\s@]+$/;
const FIELD_HANDLE_RE = /^@([\w.]+)@((?:[\w-]+\.)+[\w-]+)$/;

/** Scheme-less display text for a URL (`https://x.example/` → `x.example`). */
function displayUrl(url: string): string {
  const s = url.replace(/^https?:\/\//i, "");
  return s.endsWith("/") && s.indexOf("/") === s.length - 1
    ? s.slice(0, -1)
    : s;
}

interface FieldLink {
  href: string;
  text: string;
  external: boolean;
}

/**
 * The single link a field value boils down to — a bare URL, a sole
 * `<a>` anchor (remote fields arrive pre-rendered), or an email
 * address. Anything more complex renders as sanitized HTML.
 */
function fieldLink(value: string): FieldLink | null {
  const trimmed = value.trim();
  const url = safeHttpUrl(trimmed);
  if (url) return { href: url, text: displayUrl(url), external: true };
  if (FIELD_EMAIL_RE.test(trimmed)) {
    return { href: `mailto:${trimmed}`, text: trimmed, external: false };
  }
  const handle = FIELD_HANDLE_RE.exec(trimmed);
  if (handle) {
    return {
      href: `https://${handle[2]}/@${handle[1]}`,
      text: trimmed,
      external: true,
    };
  }
  if (trimmed.startsWith("<")) {
    const doc = new DOMParser().parseFromString(trimmed, "text/html");
    const nodes = [...doc.body.childNodes].filter(
      (n) => !(n.nodeType === Node.TEXT_NODE && !n.textContent?.trim()),
    );
    const sole = nodes.length === 1 ? nodes[0] : null;
    if (sole instanceof HTMLAnchorElement) {
      const href = safeHttpUrl(sole.getAttribute("href"));
      if (href) {
        const text = sole.textContent?.trim() || href;
        return {
          href,
          text: safeHttpUrl(text) ? displayUrl(text) : text,
          external: true,
        };
      }
    }
  }
  return null;
}

const fieldsView = computed(() =>
  (account.value?.fields ?? []).map((f) => ({
    ...f,
    link: fieldLink(f.value),
    html: sanitizeHtml(f.value, { emojis: account.value?.emojis }),
  })),
);

const avatarUrl = computed(
  () => safeHttpUrl(account.value?.avatar) ?? undefined,
);
/**
 * Banner and avatar as viewer attachments, in the header's visual
 * order — the click target picks `initialIndex`, the arrows move
 * between the two.
 */
const profileMedia = computed<MediaAttachment[]>(() => {
  const a = account.value;
  const mk = (id: string, url: string): MediaAttachment => ({
    id,
    type: "image",
    url,
    preview_url: url,
    remote_url: null,
    description: a?.display_name || a?.acct || null,
    blurhash: null,
  });
  return [
    ...(headerUrl.value ? [mk("header", headerUrl.value)] : []),
    ...(avatarUrl.value ? [mk("avatar", avatarUrl.value)] : []),
  ];
});
const viewerIndex = ref<number | null>(null);
function openViewer(id: string) {
  const i = profileMedia.value.findIndex((m) => m.id === id);
  if (i >= 0) viewerIndex.value = i;
}
const isOwn = computed(() => auth.account?.id === account.value?.id);
/** Staff role on the local instance — drives the Admin/Mod badge. */
const staffRole = computed(() =>
  account.value?.yonder?.role === "admin" ||
  account.value?.yonder?.role === "moderator"
    ? account.value.yonder.role
    : null,
);
/** Blocked, suspended and moved accounts render imagery in grayscale. */
const avatarGrayscale = computed(
  () =>
    Boolean(rel.value?.blocking) ||
    Boolean(account.value?.suspended) ||
    Boolean(account.value?.moved),
);
/** Move target for the Mastodon-style banner — a suspended
 * destination falls back to the plain "no longer available" card. */
const movedTarget = computed(() => {
  const m = account.value?.moved;
  return m && !m.suspended ? m : null;
});
const movedAvatar = computed(() => movedTarget.value?.avatar || undefined);
const movedHandle = computed(() => {
  const m = movedTarget.value;
  if (!m) return "";
  return m.acct.includes("@")
    ? `@${m.acct}`
    : `@${m.acct}@${localDomain.value}`;
});
const limitedReveal = ref(false);
/**
 * A limited profile still serves its posts to everyone (the API is
 * honest — the hide is a client-side gate, Mastodon-style): the
 * owner and followers see the timeline straight away, everyone else
 * gets a notice with a "Show posts anyway" opt-in.
 */
const limitedHidden = computed(
  () =>
    Boolean(account.value?.limited) &&
    !isOwn.value &&
    !rel.value?.following &&
    !limitedReveal.value,
);
async function revealLimited() {
  limitedReveal.value = true;
  await Promise.all([loadStatuses(), loadPinned()]);
}
/**
 * Local accts carry no domain — qualify them with the instance's own
 * (from the entity when loaded, the serving hostname otherwise) so the
 * header always shows the full `@user@domain`.
 */
const localDomain = computed(
  () => instance.entity?.domain ?? window.location.hostname,
);
const handle = computed(() => {
  const a = account.value;
  if (!a) return "";
  return a.acct.includes("@")
    ? `@${a.acct}`
    : `@${a.acct}@${localDomain.value}`;
});

/**
 * Public posts feed URL for local profiles (`/users/{u}.rss`). Remote
 * accounts are fed by their origin instance, so no icon is shown.
 */
const feedHref = computed(() => {
  const a = account.value;
  if (!a || a.acct.includes("@")) return null;
  return `/users/${encodeURIComponent(a.username)}.rss`;
});

/**
 * The account's creation stamp — registration time for local
 * accounts, the origin server's `published` claim for remote ones
 * (the backend mirrors the actor doc into `created_at`). Renders
 * Mastodon's "Joined <month year>" line.
 */
const joinedAt = computed(() => {
  const iso = account.value?.created_at;
  if (!iso || Number.isNaN(new Date(iso).getTime())) return null;
  return iso;
});

const copied = ref(false);
let copiedTimer: ReturnType<typeof setTimeout> | undefined;
async function copyHandle() {
  if (!handle.value) return;
  await navigator.clipboard.writeText(handle.value);
  copied.value = true;
  clearTimeout(copiedTimer);
  copiedTimer = setTimeout(() => (copied.value = false), 2000);
}
const menuItems = computed<MenuItem[]>(() => {
  const r = rel.value;
  const a = account.value;
  if (!a || r?.blocked_by) return [];
  const domain = a.acct.split("@")[1];
  const items: MenuItem[] = [
    { id: "mention", label: t("profile.mention"), icon: "at" },
    { id: "dm", label: t("profile.dm"), icon: "envelope" },
    { id: "note", label: t("profile.note"), icon: "note-sticky" },
    { id: "lists", label: t("profile.lists"), icon: "list-ul" },
  ];
  if (domain && safeHttpUrl(a.url))
    items.push({
      id: "open-remote",
      label: t("profile.openOnInstance", { domain }),
      icon: "arrow-up-right-from-square",
    });
  // Backfill the remote actor's outbox — remote accounts only.
  if (domain && auth.isLoggedIn)
    items.push({
      id: "sync-remote",
      label: t("profile.syncRemote", { domain }),
      icon: "server",
    });
  if (r?.following)
    items.push({
      id: "hide-boosts",
      label:
        r.showing_reblogs === false
          ? t("profile.showBoosts")
          : t("profile.hideBoosts"),
      icon: "retweet",
    });
  items.push(
    {
      id: "mute",
      label: r?.muting ? t("profile.unmute") : t("profile.mute"),
      icon: "volume-xmark",
      danger: true,
    },
    {
      id: "block",
      label: r?.blocking ? t("profile.unblock") : t("profile.block"),
      icon: "ban",
      danger: true,
    },
  );
  if (domain)
    items.push({
      id: "domain",
      label: t("profile.blockDomain"),
      icon: "globe",
      danger: true,
    });
  items.push({
    id: "report",
    label: t("profile.report"),
    icon: "flag",
    danger: true,
  });
  if (auth.isStaff && !isOwn.value) {
    items.push(
      {
        id: "admin-limit",
        label: a.limited
          ? t("admin.users.actions.unlimit")
          : t("profile.adminLimit"),
        icon: "comment-slash",
        danger: true,
      },
      {
        id: "admin-suspend",
        label: a.suspended
          ? t("admin.users.actions.unsuspend")
          : t("profile.adminSuspend"),
        icon: "user-slash",
        danger: true,
      },
    );
  }
  if (auth.isAdmin && !isOwn.value) {
    items.push({
      id: "admin-delete",
      label: t("profile.adminDelete"),
      icon: "user-xmark",
      danger: true,
    });
    // Roles live on local accounts only — `set_role` 404s on remote
    // rows (domain IS NULL guard), so offering it there can only fail.
    if (!domain)
      items.push({
        id: "admin-mod",
        label: t("profile.adminMakeMod"),
        icon: "user-shield",
      });
  }
  return items;
});

async function loadStatuses(more = false) {
  if (!account.value) return;
  // Sentinel-driven pagination can fire while a fetch is already
  // running — don't stack a second `max_id` page on top of it.
  if (more && (statusesLoading.value || !nextCursor.value)) return;
  const max_id =
    more && nextCursor.value
      ? (new URL(nextCursor.value, location.origin).searchParams.get(
          "max_id",
        ) ?? undefined)
      : undefined;
  statusesLoading.value = true;
  try {
    const page = await accountStatuses(account.value.id, {
      max_id,
      only_media: tab.value === "media" || undefined,
      exclude_replies:
        tab.value === "posts" && !showReplies.value ? true : undefined,
      exclude_reblogs:
        tab.value === "posts" && !showBoosts.value ? true : undefined,
    });
    statuses.value = more ? [...statuses.value, ...page.items] : page.items;
    nextCursor.value = page.next;
  } finally {
    statusesLoading.value = false;
  }
}

// §16 Events tab — the account's events through the events list API
// (visibility-scoped server-side; remote accounts resolve through the
// same endpoint when their events are known locally).
const eventItems = ref<Status[]>([]);
const eventsCursor = ref<string | undefined>();
const eventsLoading = ref(false);
const eventsError = ref<string | null>(null);
// Bumped whenever the displayed account changes; a request started
// for an earlier account must not write into the current list.
let eventsGen = 0;

async function loadEvents(more = false) {
  const a = account.value;
  if (!a) return;
  // One request at a time: a repeated tab switch while the first page
  // is in flight must not start a duplicate (the in-flight one lands).
  // `resolve()` clears `eventsLoading` before reloading for a new account.
  if (eventsLoading.value || (more && !eventsCursor.value)) return;
  const gen = eventsGen;
  eventsLoading.value = true;
  eventsError.value = null;
  try {
    const page = await listEvents({
      scope: `account:${a.id}`,
      limit: 20,
      cursor: more ? eventsCursor.value : undefined,
      include_cancelled: true,
    });
    if (gen !== eventsGen) return;
    eventItems.value = more ? [...eventItems.value, ...page.items] : page.items;
    eventsCursor.value = cursorOf(page.next);
  } catch {
    if (gen !== eventsGen) return;
    eventsError.value = t("common.error");
  } finally {
    if (gen === eventsGen) eventsLoading.value = false;
  }
}

/** Collections visible to this viewer on the displayed profile. A 404 or
 * older-server failure simply means "no tab", matching the feature gate. */
async function loadCollections() {
  const a = account.value;
  if (!a) return;
  const gen = collectionsGen;
  await instance.ensure();
  if (gen !== collectionsGen) return;
  if (!instance.collectionsEnabled) {
    profileCollections.value = [];
    return;
  }
  collectionsLoading.value = true;
  collectionsError.value = null;
  try {
    const items = await accountCollections(a.id);
    if (gen === collectionsGen) profileCollections.value = items;
  } catch (e) {
    if (gen !== collectionsGen) return;
    profileCollections.value = [];
    collectionsError.value = e instanceof Error ? e.message : String(e);
  } finally {
    if (gen === collectionsGen) collectionsLoading.value = false;
  }
}

/** `?pinned=true` — local pins and remote featured items alike.
 * Best-effort: a failed read just leaves the section empty rather
 * than blanking the whole profile. */
async function loadPinned() {
  if (!account.value) return;
  try {
    pinnedStatuses.value = (
      await accountStatuses(account.value.id, { pinned: true })
    ).items;
  } catch {
    pinnedStatuses.value = [];
  }
}

// Infinite scroll — same sentinel semantics as the timelines. The
// sentinel mounts late (the list waits on `resolve()`); the
// directive starts observing the moment the element renders.
const { vInfinite, ioSupported } = useInfiniteScroll(
  () => Boolean(nextCursor.value) && !statusesLoading.value,
  () => loadStatuses(true),
);

// A remote `@user@domain` lookup 404s while the server finishes
// resolving it in the background (its inline WebFinger attempt
// missed or timed out) — retry once after a beat so the profile
// appears without a manual reload. `retriedAcct` caps it at one
// retry per handle.
let retriedAcct: string | null = null;

async function resolve(): Promise<void> {
  state.value = "loading";
  actionError.value = null;
  try {
    let a: Account;
    if (route.name === "profile-id") {
      a = await getAccount(String(route.params.id));
    } else if (route.name === "profile-acct") {
      a = await lookup(String(route.params.acct));
    } else {
      // `/profile` without a resolved account — nothing to look up.
      state.value = "not-found";
      return;
    }
    // Group actors have their canonical surface under `/c/…`; an
    // `/@group` URL still resolves (Mastodon compatibility) but lands
    // on the channel/forum presentation immediately.
    if (a.group) {
      await router.replace(`/c/${encodeURIComponent(a.acct)}`);
      return;
    }
    // Mastodon-style moved presentation: the old profile stays
    // rendered (with a destination banner) rather than auto-following
    // the `moved` chain — explicit navigation to the target is the
    // user's choice.
    account.value = a;
    state.value = "ok";
    rel.value = null;
    if (auth.isLoggedIn && !isOwn.value) {
      try {
        rel.value = (await getRelationships([a.id]))[0] ?? null;
      } catch {
        /* relationship is best-effort */
      }
    }
    statuses.value = [];
    pinnedStatuses.value = [];
    nextCursor.value = undefined;
    // The Events tab state belongs to the resolved account — without
    // this, navigating between profiles while on the Events tab keeps
    // showing the previous account's events.
    eventsGen++;
    collectionsGen++;
    eventItems.value = [];
    eventsCursor.value = undefined;
    eventsLoading.value = false;
    eventsError.value = null;
    profileCollections.value = [];
    collectionsLoading.value = false;
    collectionsError.value = null;
    limitedReveal.value = false;
    void loadCollections();
    if (!limitedHidden.value) await Promise.all([loadStatuses(), loadPinned()]);
    if (tab.value === "events") void loadEvents();
  } catch (e) {
    if (e instanceof ApiError && e.status === 401) state.value = "sign-in";
    else if (e instanceof ApiError && (e.status === 404 || e.status === 422)) {
      const acct =
        route.name === "profile-acct" ? String(route.params.acct) : null;
      if (acct?.includes("@") && retriedAcct !== acct) {
        retriedAcct = acct;
        // Stay on the loading state — the background resolve job
        // typically lands within a couple of seconds.
        setTimeout(() => {
          if (
            route.name === "profile-acct" &&
            String(route.params.acct) === acct &&
            state.value === "loading"
          ) {
            void resolve();
          }
        }, 3000);
      } else {
        state.value = "not-found";
      }
    } else state.value = "error";
  }
}

/** Surface action failures instead of dropping them on the floor. */
async function tryRun(fn: () => Promise<void>) {
  if (actionBusy.value) return;
  actionError.value = null;
  actionBusy.value = true;
  try {
    await fn();
  } catch (e) {
    actionError.value =
      e instanceof ApiError && e.status === 409
        ? t("profile.lastAdmin")
        : t("common.error");
  } finally {
    actionBusy.value = false;
  }
}

async function refreshRel() {
  if (!account.value || !auth.isLoggedIn) return;
  rel.value = (await getRelationships([account.value.id]))[0] ?? null;
}

async function toggleFollow() {
  const a = account.value;
  if (!a) return;
  await tryRun(async () => {
    if (rel.value?.following || rel.value?.requested) {
      const { unfollow } = await import("@/api/accounts");
      await unfollow(a.id);
    } else {
      await follow(a.id);
    }
    await refreshRel();
  });
}
async function toggleSubscribe() {
  const a = account.value;
  if (!a) return;
  await tryRun(async () => {
    if (rel.value?.subscribing || rel.value?.notifying) await unsubscribe(a.id);
    else await subscribe(a.id);
    await refreshRel();
  });
}

const DESTRUCTIVE = new Set([
  "block",
  "domain",
  "report",
  "admin-limit",
  "admin-suspend",
  "admin-delete",
  "admin-mod",
]);

async function onMenu(item: MenuItem) {
  if (DESTRUCTIVE.has(item.id)) {
    confirmAction.value = item;
    return;
  }
  await run(item.id);
}

async function run(id: string) {
  const a = account.value;
  if (!a) return;
  await tryRun(async () => {
    switch (id) {
      case "mention":
        compose.openMention(a.acct);
        router.push("/compose");
        break;
      case "dm":
        compose.openDirect(a.acct);
        router.push("/compose");
        break;
      case "note":
        openNote();
        break;
      case "lists":
        openListPicker();
        break;
      case "open-remote": {
        const url = safeHttpUrl(a.url);
        if (url) window.open(url, "_blank", "noopener,noreferrer");
        break;
      }
      case "hide-boosts":
        await follow(a.id, {
          reblogs: !(rel.value?.showing_reblogs !== false),
        });
        await refreshRel();
        break;
      case "mute":
        if (rel.value?.muting) await unmuteAccount(a.id);
        else await muteAccount(a.id);
        await refreshRel();
        break;
      case "block":
        if (rel.value?.blocking) await unblockAccount(a.id);
        else await blockAccount(a.id);
        await refreshRel();
        break;
      case "domain": {
        const domain = a.acct.split("@")[1];
        if (rel.value?.domain_blocking) await unblockDomain(domain);
        else await blockDomain(domain);
        await refreshRel();
        break;
      }
      case "sync-remote": {
        const res = await syncRemoteAccount(a.id);
        toasts.push({
          text: t("profile.syncRemoteDone", { count: res.imported }),
          kind: "success",
          icon: "server",
        });
        await Promise.all([loadStatuses(), loadPinned()]);
        break;
      }
      case "report":
        await fileReport({ account_id: a.id });
        break;
      case "admin-limit":
        if (a.limited) await reverseAdminAction(a.id, "unsilence");
        else await adminAccountAction(a.id, { type: "limit" });
        await refreshAccount();
        break;
      case "admin-suspend":
        if (a.suspended) await reverseAdminAction(a.id, "unsuspend");
        else await adminAccountAction(a.id, { type: "suspend" });
        await refreshAccount();
        break;
      case "admin-delete":
        await adminAccountAction(a.id, { type: "delete" });
        break;
      case "admin-mod":
        await setRole(a.id, "moderator");
        await refreshAccount();
        break;
    }
  });
}

// Re-read the entity so badges and menu labels reflect the new
// moderation state (suspend/delete revoke access server-side too).
async function refreshAccount() {
  if (!account.value) return;
  account.value = await getAccount(account.value.id);
}

const listsOpen = ref(false);
const listsLoading = ref(false);
const listsError = ref<string | null>(null);
const myLists = ref<ListEntity[]>([]);
const listMemberIds = ref<Set<string>>(new Set());
const listsBusy = ref<Set<string>>(new Set());
const newListTitle = ref("");
const listCreating = ref(false);

function openListPicker() {
  listsOpen.value = true;
  listsLoading.value = true;
  listsError.value = null;
  newListTitle.value = "";
  const a = account.value;
  if (!a) return;
  Promise.all([listLists(), getAccountLists(a.id)])
    .then(([mine, memberOf]) => {
      myLists.value = mine;
      listMemberIds.value = new Set(memberOf.map((l) => l.id));
    })
    .catch(() => {
      listsError.value = t("common.error");
    })
    .finally(() => {
      listsLoading.value = false;
    });
}

async function toggleListMembership(list: ListEntity) {
  const a = account.value;
  if (!a || listsBusy.value.has(list.id)) return;
  const busy = new Set(listsBusy.value);
  busy.add(list.id);
  listsBusy.value = busy;
  const member = listMemberIds.value.has(list.id);
  try {
    if (member) await removeListMembers(list.id, [a.id]);
    else await addListMembers(list.id, [a.id]);
    const next = new Set(listMemberIds.value);
    if (member) next.delete(list.id);
    else next.add(list.id);
    listMemberIds.value = next;
  } catch {
    listsError.value = t("common.error");
  } finally {
    const done = new Set(listsBusy.value);
    done.delete(list.id);
    listsBusy.value = done;
  }
}

// Creating from the picker adds the account straight onto the new
// list — that's the intent behind opening "Add to list".
async function createListFromPicker() {
  const a = account.value;
  const title = newListTitle.value.trim();
  if (!a || !title || listCreating.value) return;
  listCreating.value = true;
  listsError.value = null;
  try {
    const l = await createList({ title });
    myLists.value = [...myLists.value, l];
    newListTitle.value = "";
    await addListMembers(l.id, [a.id]);
    listMemberIds.value = new Set(listMemberIds.value).add(l.id);
  } catch {
    listsError.value = t("common.error");
  } finally {
    listCreating.value = false;
  }
}

function openNote() {
  noteText.value = rel.value?.note ?? "";
  noteError.value = null;
  noteOpen.value = true;
}

async function saveNote() {
  if (!account.value || noteSaving.value) return;
  noteSaving.value = true;
  noteError.value = null;
  try {
    await setNote(account.value.id, noteText.value);
    noteOpen.value = false;
    await refreshRel();
  } catch {
    noteError.value = t("common.error");
  } finally {
    noteSaving.value = false;
  }
}

async function confirmRun() {
  const item = confirmAction.value;
  confirmAction.value = null;
  if (item) await run(item.id);
}

watch([account, state], () => {
  const app = t("app.name");
  const a = account.value;
  // Mastodon's profile title: `Display Name (@user@domain)`. A blank
  // display name falls back to the username, matching the profile h1.
  if (state.value === "ok" && a) {
    const name = a.display_name || a.username;
    document.title = `${name} (@${a.acct}) — ${app}`;
  } else if (state.value !== "loading") {
    document.title = `${t("route.profile.title")} — ${app}`;
  }
});

// A card's own delete — or a streamed one — drops the status from
// both lists without waiting for a reload.
function dropRemoved(id: string) {
  statuses.value = dropFromStatusList(statuses.value, id);
  pinnedStatuses.value = dropFromStatusList(pinnedStatuses.value, id);
}

// Live edits/deletes land on the displayed statuses — the profile
// timeline is not store-backed, so it patches its own list.
useStatusEvents({
  onStatus: (s) => {
    statuses.value = patchStatusList(statuses.value, s);
    pinnedStatuses.value = patchStatusList(pinnedStatuses.value, s);
  },
  onDelete: dropRemoved,
});

watch(
  () => route.fullPath,
  () => {
    void resolve();
  },
  { immediate: true },
);
watch(tab, () => {
  if (tab.value === "events") {
    void loadEvents();
    return;
  }
  if (tab.value === "collections") return;
  statuses.value = [];
  nextCursor.value = undefined;
  void loadStatuses();
});
// Unlike Events, the Collections tab is data-dependent: when a profile
// switch yields no visible collections, fall back rather than stranding
// the user on a tab that is no longer rendered.
watch(profileCollections, (items) => {
  if (!items.length && tab.value === "collections") tab.value = "posts";
});
// The replies/boosts toggles only shape the posts list — they must not
// refetch the Events tab.
watch([showReplies, showBoosts], () => {
  if (tab.value === "events" || tab.value === "collections") return;
  statuses.value = [];
  nextCursor.value = undefined;
  void loadStatuses();
});
</script>

<template>
  <main class="page profile">
    <template v-if="state === 'loading'">
      <div role="status" :aria-label="t('common.loading')">
        <Skeleton class="profile-skel__banner" height="10rem" />
        <div class="profile-skel__top">
          <Skeleton circle width="96px" />
          <div class="profile-skel__names">
            <Skeleton width="40%" height="1.4em" />
            <Skeleton width="60%" height="0.85em" />
          </div>
        </div>
        <div class="timeline">
          <StatusCardSkeleton v-for="n in 2" :key="n" />
        </div>
      </div>
    </template>
    <p v-else-if="state === 'not-found'">{{ t("profile.notFound") }}</p>
    <p v-else-if="state === 'error'" role="alert">
      {{ t("profile.loadError") }}
    </p>
    <div v-else-if="state === 'sign-in'" class="profile__signin">
      <p>{{ t("profile.signInToView") }}</p>
      <router-link to="/login">{{ t("nav.signIn") }}</router-link>
    </div>
    <template v-else-if="account">
      <ActorHero
        :header-url="headerUrl"
        :avatar-url="avatarUrl"
        :avatar-name="account.display_name || account.acct"
        :grayscale="avatarGrayscale"
        media-viewable
        :banner-label="t('profile.viewBanner')"
        :avatar-label="t('profile.viewAvatar')"
        @open-media="openViewer"
      >
        <template #notice>
          <div v-if="movedTarget" class="profile__moved">
            <p class="profile__moved-lead">
              {{
                t("profile.movedIndication", {
                  name: account.display_name || account.username,
                })
              }}
            </p>
            <div class="profile__moved-target">
              <Avatar
                :src="movedAvatar"
                :name="movedTarget.display_name || movedTarget.username"
              />
              <div class="profile__moved-id">
                <EmojiText
                  class="profile__moved-name"
                  :text="movedTarget.display_name || movedTarget.username"
                  :emojis="movedTarget.emojis"
                />
                <span class="profile__moved-acct">{{ movedHandle }}</span>
              </div>
              <router-link
                :to="`/@${movedTarget.acct}`"
                class="profile__moved-go"
                >{{ t("profile.goToProfile") }}</router-link
              >
            </div>
          </div>
          <p
            v-else-if="account.moved || account.yonder?.moved_unavailable"
            class="profile__moved profile__moved--unavailable"
          >
            {{ t("profile.movedUnavailable") }}
          </p>
        </template>
        <template #actions>
          <template v-if="!rel?.blocked_by">
            <router-link
              v-if="isOwn"
              to="/settings/profile"
              class="profile__edit"
              >{{ t("profile.edit") }}</router-link
            >
            <template v-else-if="auth.isLoggedIn">
              <Button
                v-if="!account.moved"
                :loading="actionBusy"
                @click="toggleFollow"
              >
                <FontAwesomeIcon
                  :icon="rel?.following ? 'user-check' : 'user-plus'"
                />
                {{
                  rel?.following
                    ? t("profile.unfollow")
                    : rel?.requested
                      ? t("profile.requested")
                      : t("profile.follow")
                }}
              </Button>
              <Button
                v-if="rel?.following"
                variant="secondary"
                :disabled="actionBusy"
                @click="toggleSubscribe"
              >
                {{
                  rel.subscribing || rel.notifying
                    ? t("profile.unsubscribe")
                    : t("profile.subscribe")
                }}
              </Button>
            </template>
            <Menu
              v-if="auth.isLoggedIn && !isOwn"
              :items="menuItems"
              :label="t('profile.actions')"
              @select="onMenu"
            />
          </template>
        </template>
        <h1 class="profile__name">
          <EmojiText
            :text="account.display_name || account.username"
            :emojis="account.emojis"
          />
        </h1>
        <p class="profile__handle">
          <span class="profile__handle-text">{{ handle }}</span>
          <button
            type="button"
            class="profile__handle-copy"
            :title="
              copied ? t('profile.handleCopied') : t('profile.copyHandle')
            "
            :aria-label="
              copied ? t('profile.handleCopied') : t('profile.copyHandle')
            "
            @click="copyHandle"
          >
            <FontAwesomeIcon :icon="copied ? 'check' : 'copy'" />
          </button>
          <a
            v-if="feedHref"
            class="profile__handle-feed"
            :href="feedHref"
            :title="t('common.feed')"
            :aria-label="t('common.feed')"
          >
            <FontAwesomeIcon icon="rss" />
          </a>
        </p>
        <div class="profile__badges">
          <p v-if="staffRole" class="profile__badge profile__badge--staff">
            {{ t(`profile.badge.${staffRole}`) }}
          </p>
          <p v-if="rel?.followed_by" class="profile__badge">
            {{ t("profile.followsYou") }}
          </p>
          <p v-if="rel?.blocking" class="profile__badge">
            {{ t("profile.badge.blocked") }}
          </p>
          <p v-if="rel?.muting" class="profile__badge">
            {{ t("profile.badge.muted") }}
          </p>
          <p v-if="account.limited" class="profile__badge profile__badge--warn">
            {{ t("profile.badge.limited") }}
          </p>
          <p
            v-if="account.suspended"
            class="profile__badge profile__badge--warn"
          >
            {{ t("profile.badge.suspended") }}
          </p>
          <p
            v-if="rel?.blocked_by"
            class="profile__badge profile__badge--danger"
          >
            {{ t("profile.blockedYou") }}
          </p>
        </div>
        <div class="profile__counters">
          <router-link
            :to="`/@${account.acct}/followers`"
            class="profile__counter"
          >
            <i18n-t
              keypath="profile.followers"
              :plural="account.followers_count"
            >
              <template #count>
                <strong
                  class="profile__counter-num"
                  :title="fullCount(account.followers_count)"
                  >{{ compactCount(account.followers_count) }}</strong
                >
              </template>
            </i18n-t>
          </router-link>
          <router-link
            :to="`/@${account.acct}/following`"
            class="profile__counter"
          >
            <i18n-t
              keypath="profile.following"
              :plural="account.following_count"
            >
              <template #count>
                <strong
                  class="profile__counter-num"
                  :title="fullCount(account.following_count)"
                  >{{ compactCount(account.following_count) }}</strong
                >
              </template>
            </i18n-t>
          </router-link>
          <span class="profile__counter">
            <i18n-t keypath="profile.statuses" :plural="account.statuses_count">
              <template #count>
                <strong
                  class="profile__counter-num"
                  :title="fullCount(account.statuses_count)"
                  >{{ compactCount(account.statuses_count) }}</strong
                >
              </template>
            </i18n-t>
          </span>
        </div>
        <p v-if="actionError" class="profile__alert" role="alert">
          {{ actionError }}
        </p>
        <div v-if="bio" class="profile__bio" v-html="bio" />
        <dl v-if="account.fields.length" class="profile__fields">
          <template v-for="f in fieldsView" :key="f.name">
            <dt><EmojiText :text="f.name" :emojis="account.emojis" /></dt>
            <dd :class="{ 'profile__field--verified': f.verified_at }">
              <a
                v-if="f.link"
                :href="f.link.href"
                :target="f.link.external ? '_blank' : undefined"
                rel="nofollow noopener noreferrer"
                ><EmojiText :text="f.link.text" :emojis="account.emojis"
              /></a>
              <FontAwesomeIcon
                v-if="f.verified_at"
                icon="circle-check"
                class="verified"
                :title="t('profile.verified')"
              />
              <span v-else-if="!f.link" v-html="f.html" />
            </dd>
          </template>
        </dl>
        <p
          v-if="joinedAt"
          class="profile__joined"
          :title="formatAbsoluteDate(joinedAt)"
        >
          <FontAwesomeIcon icon="calendar-days" />
          {{ t("profile.joined", { date: formatMonthYear(joinedAt) }) }}
        </p>
        <div v-if="rel?.note" class="profile__note">
          <div class="profile__note-head">
            <h2 class="profile__note-title">
              <FontAwesomeIcon icon="note-sticky" />
              {{ t("profile.noteTitle") }}
            </h2>
            <Button variant="secondary" size="sm" @click="openNote">
              {{ t("status.edit") }}
            </Button>
          </div>
          <p class="profile__note-text">{{ rel.note }}</p>
        </div>
      </ActorHero>
      <div v-if="limitedHidden" class="profile__limited">
        <p>
          <FontAwesomeIcon icon="comment-slash" />
          {{ t("profile.limitedNotice") }}
        </p>
        <Button
          variant="secondary"
          :loading="statusesLoading"
          @click="revealLimited"
        >
          {{ t("profile.showPostsAnyway") }}
        </Button>
      </div>
      <template v-else>
        <Tabs v-model="tab" :items="tabs" :label="t('profile.tabs')" />
        <div v-if="tab === 'posts'" class="profile__toggles">
          <label
            ><input v-model="showReplies" type="checkbox" />
            {{ t("profile.showReplies") }}</label
          >
          <label
            ><input v-model="showBoosts" type="checkbox" />
            {{ t("profile.showBoostsTab") }}</label
          >
        </div>
        <div class="timeline" :aria-busy="statusesLoading || undefined">
          <template v-if="tab === 'events'">
            <StatusCard
              v-for="s in eventItems"
              :key="`event-${s.id}`"
              :status="s"
              @removed="
                (id: string) =>
                  (eventItems = eventItems.filter((i) => i.id !== id))
              "
            />
            <template v-if="eventsLoading">
              <StatusCardSkeleton v-for="n in 2" :key="`ev-skel-${n}`" />
            </template>
            <p
              v-else-if="eventsError"
              class="profile__lists-error"
              role="alert"
            >
              {{ eventsError }}
            </p>
            <p v-else-if="!eventItems.length" class="timeline__state">
              {{ t("profile.noEvents") }}
            </p>
            <div v-if="eventsCursor" class="profile__more">
              <Button
                variant="secondary"
                :loading="eventsLoading"
                @click="loadEvents(true)"
              >
                {{ t("common.loadMore") }}
              </Button>
            </div>
          </template>
          <template v-else-if="tab === 'collections'">
            <p v-if="collectionsLoading" class="timeline__state" role="status">
              {{ t("common.loading") }}
            </p>
            <p
              v-else-if="collectionsError"
              class="profile__lists-error"
              role="alert"
            >
              {{ collectionsError }}
            </p>
            <ul v-else class="profile__collections">
              <li
                v-for="collection in profileCollections"
                :key="collection.id"
                class="profile__collection"
                data-testid="profile-collection-card"
              >
                <router-link
                  v-if="collection.source === 'local'"
                  :to="`/collections/${encodeURIComponent(collection.id)}`"
                  class="profile__collection-title"
                >
                  {{ collection.title }}
                </router-link>
                <span v-else class="profile__collection-title">
                  {{ collection.title }}
                </span>
                <span class="profile__collection-meta">
                  {{ t(`collections.visibility.${collection.visibility}`) }} ·
                  {{ t("collections.itemCount", collection.items_count) }} ·
                  {{
                    collection.source === "local"
                      ? t("collections.sourceLocal")
                      : collection.source
                  }}
                </span>
                <p
                  v-if="collection.description"
                  class="profile__collection-description"
                >
                  {{ collection.description }}
                </p>
              </li>
            </ul>
          </template>
          <template v-else>
            <template v-if="tab === 'posts'">
              <StatusCard
                v-for="s in pinnedStatuses"
                :key="`pinned-${s.id}`"
                :status="s"
                pinned-context
                @removed="dropRemoved"
                @pinned="loadPinned"
              />
            </template>
            <StatusCard
              v-for="s in statuses"
              :key="s.id"
              :status="s"
              @removed="dropRemoved"
              @pinned="loadPinned"
            />
            <template v-if="statusesLoading">
              <StatusCardSkeleton v-for="n in 2" :key="`skel-${n}`" />
            </template>
            <div v-infinite class="timeline__sentinel" aria-hidden="true" />
            <p
              v-if="!statusesLoading && !nextCursor && statuses.length"
              class="timeline__state"
            >
              ·
            </p>
            <!-- Manual fallback for engines without IntersectionObserver. -->
            <div v-if="nextCursor && !ioSupported" class="profile__more">
              <Button
                variant="secondary"
                :loading="statusesLoading"
                @click="loadStatuses(true)"
              >
                {{ t("common.loadMore") }}
              </Button>
            </div>
          </template>
        </div>
      </template>
    </template>
    <MediaModal
      v-if="viewerIndex !== null"
      :media="profileMedia"
      :initial-index="viewerIndex"
      @close="viewerIndex = null"
    />
    <Modal
      v-if="confirmAction"
      :title="t('profile.confirmTitle')"
      @close="confirmAction = null"
    >
      <p>{{ confirmAction.label }}</p>
      <Button variant="danger" @click="confirmRun">{{
        t("common.confirm")
      }}</Button>
    </Modal>
    <Modal
      v-if="noteOpen"
      :title="t('profile.noteTitle')"
      @close="noteOpen = false"
    >
      <textarea
        v-model="noteText"
        class="profile__note-input"
        rows="4"
        maxlength="2000"
        :placeholder="t('profile.notePlaceholder')"
        :aria-label="t('profile.noteTitle')"
      />
      <p v-if="noteError" class="profile__note-error" role="alert">
        {{ noteError }}
      </p>
      <template #footer>
        <Button variant="secondary" @click="noteOpen = false">
          {{ t("ui.cancel") }}
        </Button>
        <Button :loading="noteSaving" @click="saveNote">
          {{ t("common.save") }}
        </Button>
      </template>
    </Modal>
    <Modal
      v-if="listsOpen"
      :title="t('profile.listsTitle')"
      @close="listsOpen = false"
    >
      <div v-if="listsLoading" class="profile__lists-loading">
        <Spinner />
      </div>
      <template v-else>
        <form class="profile__lists-new" @submit.prevent="createListFromPicker">
          <Input
            v-model="newListTitle"
            :label="t('lists.titleLabel')"
            :placeholder="t('profile.listsNewPlaceholder')"
          />
          <Button
            type="submit"
            size="sm"
            :loading="listCreating"
            :disabled="!newListTitle.trim()"
          >
            {{ t("lists.create") }}
          </Button>
        </form>
        <ul v-if="myLists.length" class="profile__lists">
          <li v-for="l in myLists" :key="l.id">
            <label class="profile__list-row">
              <input
                type="checkbox"
                :checked="listMemberIds.has(l.id)"
                :disabled="listsBusy.has(l.id)"
                @change="toggleListMembership(l)"
              />
              <span class="profile__list-title">{{ l.title }}</span>
              <FontAwesomeIcon
                v-if="listMemberIds.has(l.id)"
                icon="check"
                class="profile__list-check"
              />
            </label>
          </li>
        </ul>
        <div v-else class="profile__lists-empty">
          <p>{{ t("profile.listsEmpty") }}</p>
          <router-link to="/lists" @click="listsOpen = false">{{
            t("profile.listsManage")
          }}</router-link>
        </div>
        <p v-if="listsError" class="profile__lists-error" role="alert">
          {{ listsError }}
        </p>
      </template>
    </Modal>
  </main>
</template>

<style scoped>
.profile__moved {
  display: block;
  margin: var(--space-2) var(--space-4);
  padding: var(--space-3) var(--space-4);
  border-radius: var(--radius-md);
  background: var(--accent-soft);
}
.profile__moved-lead {
  margin: 0 0 var(--space-3);
  font-weight: 600;
  text-align: center;
}
.profile__moved-target {
  display: flex;
  align-items: center;
  gap: var(--space-3);
}
.profile__moved-id {
  flex: 1;
  min-width: 0;
  display: flex;
  flex-direction: column;
}
.profile__moved-name {
  font-weight: 700;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.profile__moved-acct {
  color: var(--text-secondary);
  font-size: var(--text-sm);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.profile__moved-go {
  flex-shrink: 0;
  padding: var(--space-2) var(--space-4);
  border-radius: var(--radius-md);
  background: var(--accent);
  color: var(--accent-fg);
  font-weight: 600;
  text-decoration: none;
  white-space: nowrap;
}
.profile__moved-go:hover {
  filter: brightness(1.08);
}
.profile__moved--unavailable {
  color: var(--text-secondary);
  font-weight: 600;
}
.profile__edit {
  display: inline-flex;
  align-items: center;
  padding: var(--space-2) var(--space-4);
  border: 1px solid var(--border);
  border-radius: var(--radius-md);
  color: var(--text);
  font-weight: 600;
  text-decoration: none;
}
.profile__name {
  margin: var(--space-3) 0 0;
  font-size: var(--text-2xl);
  line-height: var(--leading-tight);
  overflow-wrap: anywhere;
}
.profile__handle {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  margin: var(--space-1) 0 0;
  color: var(--text-muted);
  font-size: var(--text-sm);
}
.profile__handle-text {
  overflow-wrap: anywhere;
}
.profile__handle-copy,
.profile__handle-feed {
  flex-shrink: 0;
  padding: var(--space-1);
  border: 0;
  border-radius: var(--radius-sm);
  background: none;
  color: var(--text-muted);
  font-size: var(--text-xs);
  text-decoration: none;
  cursor: pointer;
}
.profile__handle-copy:hover,
.profile__handle-copy:focus-visible,
.profile__handle-feed:hover,
.profile__handle-feed:focus-visible {
  background: var(--bg-sunken);
  color: var(--text);
}
.profile__badges {
  display: flex;
  flex-wrap: wrap;
  gap: var(--space-2);
}
.profile__badge {
  display: inline-block;
  margin: var(--space-2) 0 0;
  padding: 0 var(--space-2);
  border-radius: var(--radius-sm);
  background: var(--bg-sunken);
  color: var(--text-muted);
  font-size: var(--text-xs);
  font-weight: 600;
  text-transform: uppercase;
}
.profile__badge--staff {
  color: var(--accent);
}
.profile__badge--warn {
  color: var(--warning);
}
.profile__badge--danger {
  color: var(--danger);
}
.profile__limited {
  display: flex;
  flex-direction: column;
  align-items: flex-start;
  gap: var(--space-3);
  padding: var(--space-4);
  border: 1px solid var(--border);
  border-radius: var(--radius-md);
  color: var(--text-muted);
  font-size: var(--text-sm);
}
.profile__limited p {
  margin: 0;
}
.profile__counters {
  display: flex;
  flex-wrap: wrap;
  gap: var(--space-2) var(--space-4);
  margin-top: var(--space-3);
  color: var(--text-muted);
  font-size: var(--text-sm);
}
.profile__counter {
  color: inherit;
  text-decoration: none;
  text-transform: capitalize;
}
.profile__counter-num {
  color: var(--text);
  font-weight: 600;
}
.profile__counter:hover {
  color: var(--text);
  text-decoration: underline;
}
.profile__alert {
  margin: var(--space-3) 0 0;
  color: var(--danger);
}
.profile__bio {
  font-size: var(--text-sm);
  margin-top: var(--space-4);
  overflow-wrap: anywhere;
}
.profile__fields {
  background: var(--bg-raised);
  display: grid;
  grid-template-columns: minmax(7rem, auto) minmax(0, 1fr);
  gap: var(--space-2) var(--space-4);
  margin: var(--space-4) 0 0;
  padding: var(--space-4) var(--space-3);
  border: 1px solid var(--border);
}
.profile__fields dt {
  max-width: 17.5em;
  font-weight: 600;
  color: var(--text-muted);
}
.profile__fields dd {
  margin: 0;
  min-width: 0;
  overflow-wrap: anywhere;
}
@media (max-width: 767px) {
  .profile__fields {
    display: flex;
    flex-direction: column;
  }
  .profile__fields dd {
    margin-bottom: var(--space-2);
    padding-bottom: var(--space-2);
    border-bottom: 1px solid var(--border);
    flex: 1;
  }
}
.profile__toggles {
  display: flex;
  flex-wrap: wrap;
  gap: var(--space-2) var(--space-4);
  margin-bottom: var(--space-4);
  color: var(--text-muted);
  font-size: var(--text-sm);
}
.profile__toggles label {
  display: inline-flex;
  align-items: center;
  gap: var(--space-2);
}
.timeline {
  border: 1px solid var(--border);
  border-radius: var(--radius-md);
  overflow: hidden;
}
.timeline__sentinel {
  height: 1px;
}
.timeline__state {
  margin: 0;
  padding: var(--space-3) 0;
  text-align: center;
  color: var(--text-muted);
}
/* The loading stand-in mirrors the real header: banner strip, the
   avatar overlapping it, then the name/handle lines. */
.profile-skel__banner {
  width: 100%;
  border-radius: var(--radius-lg);
}
.profile-skel__top {
  display: flex;
  align-items: flex-end;
  gap: var(--space-3);
  margin-top: calc(-1 * var(--space-7));
  margin-bottom: var(--space-3);
}
.profile-skel__top > .skeleton {
  margin-left: var(--space-2);
  border: 4px solid var(--bg);
}
.profile-skel__names {
  display: flex;
  flex: 1;
  min-width: 0;
  flex-direction: column;
  gap: var(--space-2);
  padding-bottom: var(--space-2);
}
.profile__more {
  margin-top: var(--space-4);
  text-align: center;
}
.profile__signin {
  padding: var(--space-6) 0;
  text-align: center;
}
.verified {
  color: var(--success);
}
.profile__fields a {
  text-decoration: none;
}
.profile__fields a:hover {
  text-decoration: underline;
}
.profile__field--verified a {
  font-weight: 600;
  margin-right: var(--space-2);
}
.profile__joined {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  margin: var(--space-3) 0 0;
  color: var(--text-muted);
  font-size: var(--text-sm);
}
.profile__note {
  margin-top: var(--space-4);
  padding: var(--space-3);
  border: 1px solid var(--border);
  border-radius: var(--radius-md);
  background: var(--bg-raised);
}
.profile__note-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: var(--space-2);
}
.profile__note-title {
  display: inline-flex;
  align-items: center;
  gap: var(--space-2);
  margin: 0;
  color: var(--text-muted);
  font-size: var(--text-sm);
  font-weight: 600;
  text-transform: uppercase;
}
.profile__note-text {
  margin: var(--space-2) 0 0;
  font-size: var(--text-sm);
  white-space: pre-wrap;
  overflow-wrap: anywhere;
}
.profile__note-input {
  display: block;
  width: 100%;
  padding: var(--space-3);
  border: 1px solid var(--border);
  border-radius: var(--radius-md);
  background: var(--bg);
  color: var(--text);
  resize: vertical;
}
.profile__note-error {
  margin: var(--space-2) 0 0;
  color: var(--danger);
  font-size: var(--text-sm);
}
.profile__lists-new {
  display: flex;
  align-items: flex-end;
  gap: var(--space-2);
  margin-bottom: var(--space-3);
}
.profile__lists-new :deep(.field) {
  flex: 1;
  min-width: 0;
}
.profile__lists {
  list-style: none;
  margin: 0;
  padding: 0;
  display: flex;
  flex-direction: column;
  gap: var(--space-1);
}
.profile__list-row {
  display: flex;
  align-items: center;
  gap: var(--space-3);
  padding: var(--space-2) var(--space-3);
  border-radius: var(--radius-md);
  cursor: pointer;
}
.profile__list-row:hover {
  background: var(--bg-sunken);
}
.profile__list-title {
  flex: 1;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.profile__list-check {
  color: var(--accent);
}
.profile__lists-loading {
  display: flex;
  justify-content: center;
  padding: var(--space-4) 0;
}
.profile__lists-empty {
  display: flex;
  flex-direction: column;
  gap: var(--space-2);
}
.profile__lists-empty p {
  margin: 0;
  color: var(--text-muted);
}
.profile__lists-error {
  margin: var(--space-2) 0 0;
  color: var(--danger);
  font-size: var(--text-sm);
}
.profile__collections {
  list-style: none;
  margin: 0;
  padding: 0;
  display: grid;
  gap: var(--space-3);
}
.profile__collection {
  padding: var(--space-3) var(--space-4);
  border: 1px solid var(--border);
  border-radius: var(--radius-lg);
  background: var(--bg-raised);
}
.profile__collection-title {
  display: block;
  color: var(--text);
  font-weight: 700;
  text-decoration: none;
}
a.profile__collection-title:hover {
  text-decoration: underline;
}
.profile__collection-meta {
  display: block;
  margin-top: var(--space-1);
  color: var(--text-faint);
  font-size: var(--text-sm);
}
.profile__collection-description {
  margin: var(--space-2) 0 0;
}
</style>

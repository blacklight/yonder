<script setup lang="ts">
import { computed, nextTick, onMounted, ref, watch } from "vue";
import { useRoute } from "vue-router";
import { useI18n } from "vue-i18n";
import Button from "@/components/ui/Button.vue";
import Modal from "@/components/ui/Modal.vue";
import PollBuilder from "./PollBuilder.vue";
import EventBuilder from "./EventBuilder.vue";
import EmojiPicker from "./EmojiPicker.vue";
import TextAutocomplete, { type AcItem } from "./TextAutocomplete.vue";
import { FontAwesomeIcon } from "@/icons";
import {
  createStatus,
  editStatus,
  getStatus,
  mediaProcessing,
  uploadMedia,
  updateMedia,
} from "@/api/statuses";
import { ApiError } from "@/api/errors";
import { customEmojis } from "@/api/emojis";
import { composeLimits } from "@/api/instance";
import { search } from "@/api/search";
import { listGroups } from "@/api/groups";
import { useComposeStore, emptyEventDraft } from "@/stores/compose";
import type { GroupAudience } from "@/stores/compose";
import { useInstanceStore } from "@/stores/instance";
import { useToastsStore } from "@/stores/toasts";
import { useSettingsStore } from "@/stores/settings";
import { useTimelineStore } from "@/stores/timeline";
import {
  NAMED_UNICODE_EMOJIS,
  type EmojiSelection,
} from "@/utils/unicodeEmoji";
import {
  browserTimeZone,
  rfc3339ToZonedLocal,
  zonedLocalToRfc3339,
} from "@/utils/timezone";
import type { EventDraft } from "@/stores/compose";
import type {
  Account,
  CustomEmoji,
  MediaAttachment,
  QuotePolicy,
  ScheduledStatus,
  Status,
  StatusVisibility,
} from "@/api/entities";

const props = defineProps<{
  /** Composer embedded in a DM thread — the visibility is pinned to
   * `direct` and the visibility picker is never shown, so a reply
   * can't leak out of the private conversation. */
  direct?: boolean;
  /** The standalone `/compose` surface — a *new* compose window.
   *  A draft's reply/quote/DM context is only live while the session
   *  that opened it is running; a stale persisted context is stripped
   *  on mount so a submission can't mis-target another thread. */
  standalone?: boolean;
}>();

const { t, locale } = useI18n();
const route = useRoute();
const compose = useComposeStore();
const toasts = useToastsStore();
const settings = useSettingsStore();
const instance = useInstanceStore();
const timelines = useTimelineStore();

const limits = ref(composeLimits(null));
// `events.enabled` from the shared instance store — off until the
// response confirms it, so the event type isn't offered before (or
// without) the server saying so.
const eventsEnabled = computed(() => instance.eventsEnabled);
const media = ref<MediaAttachment[]>([]);
const uploading = ref(false);
const posting = ref(false);
const error = ref("");
const done = ref("");
const emojiOpen = ref(false);
const scheduleOpen = ref(false);
const editId = ref<string | null>(null);
const textarea = ref<HTMLTextAreaElement | null>(null);

// ALT text is edited in a modal (an under-thumbnail input was too
// cramped for a real description). `altEditing` is the attachment
// being described; `altDraft` is committed only on Save — closing
// by Escape/backdrop discards.
const ALT_MAX = 5000; // mirrors the PUT /media description limit
const altEditing = ref<MediaAttachment | null>(null);
const altDraft = ref("");
const altError = ref("");
const altSaving = ref(false);
const altTextarea = ref<HTMLTextAreaElement | null>(null);

// One key per *submission body* — an unchanged retry reuses it so a
// repeat POST replays; editing the draft mints a fresh key so a
// committed-but-timed-out request can't swallow the new text.
const idemKey = ref(crypto.randomUUID());
let idemBody = "";

const d = computed(() => compose.draft);
// "Private conversation" — either the host pinned it (thread page)
// or the draft itself is a DM. Either way the visibility picker is
// replaced by a static label: there is no public side to flip to.
const isDirect = computed(
  () => props.direct || d.value.visibility === "direct",
);
const maxChars = computed(() => limits.value.maxCharacters);
const overLimit = computed(() => charLen.value > maxChars.value);
const charLen = computed(() => d.value.text.length);
const pollInvalid = computed(
  () =>
    d.value.poll !== null &&
    d.value.poll.options.filter((o) => o.trim()).length < 2,
);
// `min` only constrains the picker widget — a typed past value still
// reaches us. Block submit instead of relying on the server's 422.
function scheduledIsPast() {
  return (
    d.value.scheduledAt !== null &&
    new Date(d.value.scheduledAt).getTime() <= Date.now()
  );
}
const schedulePast = computed(scheduledIsPast);
const isArticle = computed(() => d.value.postType === "article");
const isEvent = computed(() => d.value.postType === "event");
const isGroupTarget = computed(() => Boolean(d.value.groupId));
// A channel target is a thread starter: explicit title wins, otherwise
// the backend consumes the CW as the title (and finally the first line).
const groupTitleHint = computed(() =>
  isGroupTarget.value && d.value.cwEnabled && !d.value.title.trim()
    ? t("compose.groupCwTitleHint")
    : null,
);
// Event authoring needs a name (shared `title`), a start time in a
// valid zone, and — unless postponed — nothing else mandatory; the
// server re-validates the full payload.
const eventInvalid = computed(() => {
  if (!isEvent.value || !d.value.event) return false;
  const ev = d.value.event;
  if (!d.value.title.trim()) return true;
  if (ev.status === "postponed") return false;
  if (!ev.startTime || !ev.timezone) return true;
  return zonedLocalToRfc3339(ev.startTime, ev.timezone) === null;
});
const canPost = computed(
  () =>
    !posting.value &&
    !overLimit.value &&
    !pollInvalid.value &&
    !schedulePast.value &&
    !uploading.value &&
    !eventInvalid.value &&
    (!isArticle.value || d.value.title.trim().length > 0) &&
    (d.value.text.trim().length > 0 ||
      media.value.length > 0 ||
      // A channel thread may be title-only: the explicit title wins,
      // otherwise the backend consumes the CW as its title.
      (isGroupTarget.value &&
        Boolean(
          d.value.title.trim() ||
          (d.value.cwEnabled && d.value.spoilerText.trim()),
        )) ||
      (isEvent.value && Boolean(d.value.event))),
);

const banner = computed(() => {
  if (editId.value) return t("compose.editing");
  if (d.value.inReplyToId)
    return t("compose.replyBanner", { user: d.value.replyToAcct });
  if (d.value.quoteId)
    return t("compose.quoteBanner", { user: d.value.quotedAcct });
  if (d.value.visibility === "direct" && !d.value.inReplyToId)
    return t("compose.directBanner");
  return null;
});

const LANGUAGES = [
  { code: "", label: "compose.detect" },
  { code: "en", label: "English" },
  { code: "ar", label: "العربية" },
  { code: "bg", label: "Български" },
  { code: "ca", label: "Catalan" },
  { code: "cn", label: "简体中文" },
  { code: "cs", label: "Czech" },
  { code: "da", label: "Dansk" },
  { code: "de", label: "Deutsch" },
  { code: "el", label: "Ελληνικα" },
  { code: "es", label: "Español" },
  { code: "fa", label: "فارسی" },
  { code: "fi", label: "Suomi" },
  { code: "fr", label: "Français" },
  { code: "he", label: "עברית" },
  { code: "hi", label: "हिन्दी" },
  { code: "hr", label: "Hrvatski" },
  { code: "hu", label: "Magyar" },
  { code: "id", label: "Bahasa Indonesia" },
  { code: "is", label: "Icelandic" },
  { code: "it", label: "Italiano" },
  { code: "ja", label: "日本語" },
  { code: "jv", label: "Basa Jawa" },
  { code: "ka", label: "ქართული" },
  { code: "km", label: "ភាសាខ្មែរ" },
  { code: "ko", label: "한국어" },
  { code: "lt", label: "Lietuvių" },
  { code: "lv", label: "Latviesu" },
  { code: "ms", label: "Bahasa Melayu" },
  { code: "nb", label: "Norsk" },
  { code: "nl", label: "Nederlands" },
  { code: "pl", label: "Polski" },
  { code: "pt", label: "Português" },
  { code: "ro", label: "Romenian" },
  { code: "ru", label: "Русский" },
  { code: "sr", label: "Srpski" },
  { code: "sl", label: "Slovenški" },
  { code: "sk", label: "Slovensky" },
  { code: "sq", label: "Shqip" },
  { code: "sv", label: "Svenska" },
  { code: "sw", label: "Swahili" },
  { code: "ta", label: "தமிழ்" },
  { code: "te", label: "తెలుగు" },
  { code: "th", label: "ไทย" },
  { code: "tl", label: "Tagalog" },
  { code: "tr", label: "Türkçe" },
  { code: "tw", label: "中文(繁體)" },
  { code: "uk", label: "Українська" },
  { code: "ur", label: "اردو" },
  { code: "uz", label: "O'zbekcha" },
  { code: "vi", label: "Tiếng Việt" },
  { code: "zh", label: "中文" },
];
const VISIBILITIES: StatusVisibility[] = [
  "public",
  "unlisted",
  "private",
  "local",
  "direct",
];
const QUOTE_POLICIES: QuotePolicy[] = [
  "anyone",
  "followers",
  "local",
  "mentioned",
  "nobody",
];
const CONTENT_TYPES = ["text/plain", "text/markdown"];
const POST_TYPES = ["note", "article", "event"];
const isGroup = computed(() => Boolean(d.value.groupId || d.value.groupAcct));
const postTypeOptions = computed(() =>
  POST_TYPES.filter(
    (pt) =>
      (!isGroup.value || pt === "note") &&
      (pt !== "event" || eventsEnabled.value),
  ),
);
const visibilityOptions = computed(() =>
  VISIBILITIES.filter(
    (v) =>
      (!isGroup.value || v !== "direct") &&
      (!d.value.groupThreadVisibility || v === d.value.groupThreadVisibility),
  ),
);
const GROUP_AUDIENCES: GroupAudience[] = ["community", "author", "combined"];
const groupAudienceOptions = computed(() =>
  GROUP_AUDIENCES.filter(
    (a) =>
      (d.value.visibility !== "local" || a !== "combined") &&
      (!d.value.groupThreadAudience || a === d.value.groupAudience),
  ),
);

function groupAudienceLabel(audience: GroupAudience): string {
  if (d.value.visibility === "local") {
    return audience === "community"
      ? "compose.groupAudience_localCommunity"
      : "compose.groupAudience_localInstance";
  }
  return `compose.groupAudience_${audience}`;
}

const groupAudienceVisible = computed(
  () =>
    isGroup.value &&
    (d.value.visibility === "private" || d.value.visibility === "local"),
);
// `null` in the draft means "still following the account default" —
// settings landing after the composer mounted can still initialize the
// select, while an explicit user pick is preserved verbatim.
const selectedQuotePolicy = computed<QuotePolicy>(
  () => d.value.quotePolicy ?? settings.settings?.quote_policy ?? "anyone",
);
const selectedReplyPolicy = computed<QuotePolicy>(
  () => d.value.replyPolicy ?? settings.settings?.reply_policy ?? "anyone",
);
// `<option>` can't carry SVG icons — emoji glyphs stand in so the
// choices are still visually distinguished inside the native picker.
const VISIBILITY_OPTION_ICONS: Record<StatusVisibility, string> = {
  public: "🌐",
  unlisted: "🔓",
  private: "🔒",
  local: "🏠",
  direct: "✉️",
};
const POST_TYPE_OPTION_ICONS: Record<string, string> = {
  note: "📝",
  article: "📄",
  event: "📅",
};
const TITLE_MAX = 500; // mirrors the server-side `name` bound
const SUMMARY_MAX = 2000; // mirrors the server-side `summary` bound

// The account's default content type applies to every fresh draft —
// reply/mention/DM seeds included — while the draft still carries the
// untouched "text/plain" sentinel and holds no user-typed text. The
// draft-ref watch catches `reset()`/`open*` without a remount (a
// manual select mutates the draft in place, so it never retriggers);
// watching settings too covers them landing after mount. `?edit=`
// keeps the edited post's own type.
const editing = typeof route.query.edit === "string" && route.query.edit !== "";
if (!editing) {
  watch(
    () => [compose.draft, settings.settings] as const,
    () => {
      compose.applyContentTypeDefault();
      compose.applyPostTypeDefault();
    },
    { immediate: true },
  );
}

onMounted(async () => {
  // Embedded composers (inline reply, quote modal) mount *after* the
  // open signal fired, so the watcher below can't focus them. After
  // nextTick the parent's mount hooks (e.g. Modal's focus) have run.
  await nextTick();
  textarea.value?.focus();
  // `ensure()` never rejects; a failed fetch leaves the defaults.
  await instance.ensure();
  limits.value = composeLimits(instance.entity);
  // `?edit=<id>` reopens the draft of an own post for `PUT /statuses`.
  const edit = route.query.edit;
  if (typeof edit === "string" && edit) {
    try {
      const s = await getStatus(edit);
      editId.value = edit;
      media.value = s.media_attachments;
      const group = s.in_reply_to_id ? null : (s.yonder?.group ?? null);
      // A dirty draft is parked, not destroyed — restored after the
      // edit is submitted (see `unstash` in the reset path below).
      if (compose.isDirty) compose.stash();
      compose.update({
        text: s.yonder?.source ?? s.content.replace(/<[^>]+>/g, ""),
        contentType: s.yonder?.content_type ?? "text/plain",
        postType: group
          ? "note"
          : s.yonder?.article
            ? "article"
            : s.yonder?.event
              ? "event"
              : "note",
        title: s.yonder?.article?.title ?? s.yonder?.event?.name ?? "",
        summary: group ? "" : (s.yonder?.article?.summary ?? ""),
        coverMediaId: group ? null : (s.yonder?.article?.cover?.id ?? null),
        event: s.yonder?.event ? eventDraftFromStatus(s) : null,
        visibility: s.visibility,
        quotePolicy:
          s.yonder?.quote_policy ?? s.yonder?.effective_quote_policy ?? null,
        replyPolicy:
          s.yonder?.reply_policy ?? s.yonder?.effective_reply_policy ?? null,
        language: s.language,
        sensitive: s.sensitive,
        cwEnabled: Boolean(s.spoiler_text),
        spoilerText: s.spoiler_text,
        mediaIds: s.media_attachments.map((m) => m.id),
        groupId: group?.id ?? null,
        groupAcct: group?.acct ?? null,
        groupAudience: group?.audience_scope ?? null,
        // An edit never carries reply/quote context.
        inReplyToId: null,
        replyToAcct: null,
        quoteId: null,
        quotedAcct: null,
        seededText: "",
        seededSpoiler: "",
        refId: null,
      });
      return;
    } catch (e) {
      error.value = e instanceof ApiError ? e.message : String(e);
    }
  }
  // A fresh standalone window drops stale reply/quote/DM context
  // (persisted from a previous session — no live opener owns it).
  // Typed text, media, settings and an explicit channel target survive.
  if (props.standalone && compose.hasContext && !compose.contextIsLive) {
    compose.clearContext();
  }
  // A persisted draft keeps attachment ids across reloads — rehydrate
  // them via the owner-only media endpoint so the previews come back.
  // A definitive "gone" (404/403) drops the id; any other failure is
  // transient, so the id survives as a placeholder tile (no preview,
  // still submitted) instead of being lost to a network blip.
  if (d.value.mediaIds.length && media.value.length === 0) {
    const found = await Promise.all(
      d.value.mediaIds.map((id) =>
        mediaProcessing(id).catch((e: unknown) =>
          e instanceof ApiError && (e.status === 404 || e.status === 403)
            ? null
            : ({ id } as MediaAttachment),
        ),
      ),
    );
    media.value = found.filter((m): m is MediaAttachment => m !== null);
    if (media.value.length !== d.value.mediaIds.length) syncMediaIds();
  }
  // New drafts pick up the account defaults from settings. A seeded
  // visibility (`direct` from a DM shortcut, or a pinned composer)
  // is never overwritten — an untouched draft is the only one that
  // takes the account default.
  const s = settings.settings as Record<string, unknown> | null;
  if (s && !props.direct && !d.value.text && !d.value.inReplyToId) {
    compose.update({
      visibility:
        d.value.visibility === "public"
          ? ((s.default_visibility as StatusVisibility) ?? "public")
          : d.value.visibility,
      language:
        (s.effective_posting_language as string | null) ??
        (s.default_posting_language as string | null) ??
        locale.value,
      sensitive: Boolean(s.default_sensitive),
    });
  }
});

// Compose opens from card actions via openSignal.
watch(
  () => compose.openSignal,
  () => {
    media.value = [];
    editId.value = null;
    scheduleOpen.value = false;
    altEditing.value = null;
    idemKey.value = crypto.randomUUID();
    textarea.value?.focus();
  },
);

async function onFiles(e: Event) {
  const files = (e.target as HTMLInputElement).files;
  if (!files) return;
  // Media and poll are mutually exclusive server-side — pick media.
  if (d.value.poll) compose.update({ poll: null });
  uploading.value = true;
  error.value = "";
  try {
    for (const f of Array.from(files)) {
      if (media.value.length >= limits.value.maxMediaAttachments) {
        error.value = t("compose.mediaLimit", {
          n: limits.value.maxMediaAttachments,
        });
        break;
      }
      media.value.push(await uploadMedia(f));
    }
    syncMediaIds();
  } catch (err) {
    error.value = err instanceof ApiError ? err.message : String(err);
  } finally {
    uploading.value = false;
    (e.target as HTMLInputElement).value = "";
  }
}

function syncMediaIds() {
  compose.update({ mediaIds: media.value.map((m) => m.id) });
}

async function setAlt(m: MediaAttachment, description: string) {
  await updateMedia(m.id, { description });
  m.description = description;
}

function openAlt(m: MediaAttachment) {
  altEditing.value = m;
  altDraft.value = m.description ?? "";
  altError.value = "";
  void nextTick(() => altTextarea.value?.focus());
}

function closeAlt() {
  altEditing.value = null;
  altError.value = "";
}

async function saveAlt() {
  const m = altEditing.value;
  if (!m || altSaving.value) return;
  altSaving.value = true;
  altError.value = "";
  try {
    await setAlt(m, altDraft.value.trim());
    altEditing.value = null;
  } catch (e) {
    altError.value = e instanceof ApiError ? e.message : String(e);
  } finally {
    altSaving.value = false;
  }
}

function removeMedia(m: MediaAttachment) {
  media.value = media.value.filter((x) => x.id !== m.id);
  if (d.value.coverMediaId === m.id) compose.update({ coverMediaId: null });
  syncMediaIds();
}

/** Article cover pick — one image attachment doubles as the AS2
 * `image`. Tapping the marked image clears the pick. */
function toggleCover(m: MediaAttachment) {
  compose.update({
    coverMediaId: d.value.coverMediaId === m.id ? null : m.id,
  });
}

/** `datetime-local` values are local time — the minimum must be too
 * (a bare `toISOString()` is UTC and lets past times through east of
 * Greenwich while blocking valid ones west of it). */
function minLocal() {
  const now = new Date();
  return new Date(now.getTime() - now.getTimezoneOffset() * 60000)
    .toISOString()
    .slice(0, 16);
}

// The picker stays open while a time is set — hiding it would make a
// pending schedule invisible. Toggling off clears the time instead.
const scheduleVisible = computed(
  () => scheduleOpen.value || d.value.scheduledAt !== null,
);
function toggleSchedule() {
  if (scheduleVisible.value) {
    scheduleOpen.value = false;
    if (d.value.scheduledAt) compose.update({ scheduledAt: null });
  } else {
    scheduleOpen.value = true;
  }
}

function togglePoll() {
  if (d.value.poll) {
    compose.update({ poll: null });
  } else {
    // Poll clears media (mutual exclusion).
    media.value = [];
    syncMediaIds();
    compose.update({
      poll: {
        options: ["", ""],
        expiresIn: limits.value.poll.minExpiration >= 86400 ? 86400 : 3600,
        multiple: false,
        hideTotals: false,
      },
      // Events can't carry polls either — leave event mode.
      ...(isEvent.value ? { postType: "note", event: null } : {}),
    });
  }
}

/** Event mode toggle — `postType: "event"` with a fresh payload in
 * the browser's zone; polls are dropped (mutual exclusion). Turning
 * it off returns to a plain note but keeps the shared title text. */
function toggleEvent() {
  if (isEvent.value) {
    compose.update({ postType: "note", event: null });
  } else {
    if (d.value.poll) compose.update({ poll: null });
    compose.update({
      postType: "event",
      event: d.value.event ?? {
        ...emptyEventDraft(),
        timezone: browserTimeZone(),
      },
    });
  }
}

// Channel picker — followed/moderated groups. The explicit id is
// submitted, so the text doesn't need a `!mention` seed.
const channelOpen = ref(false);
const channelLoading = ref(false);
const channelGroups = ref<Account[]>([]);
const channelQuery = ref("");
const channelError = ref<string | null>(null);
let channelSearchSeq = 0;
let channelSearchTimer: ReturnType<typeof setTimeout> | undefined;

async function loadChannelPickerRows(query = "") {
  const seq = ++channelSearchSeq;
  channelLoading.value = true;
  channelError.value = null;
  try {
    const rows = query
      ? // The directory endpoint scopes over local and known remote groups;
        // `q` matches name/display name/domain server-side.
        [(await listGroups({ scope: "all", q: query, limit: 20 })).items]
      : await Promise.all([
          listGroups({ scope: "subscribed", limit: 40 }).then((p) => p.items),
          listGroups({ scope: "mine", limit: 40 }).then((p) => p.items),
        ]);
    if (seq !== channelSearchSeq) return;
    const seen = new Set<string>();
    channelGroups.value = rows.flat().filter((g) => {
      if (seen.has(g.id)) return false;
      seen.add(g.id);
      return true;
    });
  } catch (e) {
    if (seq === channelSearchSeq) {
      channelGroups.value = [];
      channelError.value = e instanceof Error ? e.message : String(e);
    }
  } finally {
    if (seq === channelSearchSeq) channelLoading.value = false;
  }
}

async function openChannelPicker() {
  channelOpen.value = true;
  channelQuery.value = "";
  await loadChannelPickerRows();
}

function onChannelQuery(value: string) {
  channelQuery.value = value;
  clearTimeout(channelSearchTimer);
  channelSearchTimer = setTimeout(() => {
    void loadChannelPickerRows(value.trim());
  }, 250);
}

function pickChannel(group: Account) {
  compose.update({
    groupId: group.id,
    groupAcct: group.acct,
    visibility: "private",
    groupAudience: "community",
    postType: "note",
  });
  channelOpen.value = false;
}

/** `yonder.event` entity → `EventDraft` for `?edit=` hydration.
 * Wall times are re-zoned into `datetime-local` strings; `invitees`
 * comes back on the entity for the organizer so an edit doesn't
 * silently drop the list. */
function eventDraftFromStatus(s: Status): EventDraft {
  const ev = s.yonder?.event;
  const tz = ev?.timezone || browserTimeZone();
  const toLocal = (iso?: string | null) =>
    iso ? (rfc3339ToZonedLocal(iso, tz) ?? "") : "";
  const str = (v?: string | null) => v ?? "";
  const numStr = (v?: number | null) => (v == null ? "" : String(v));
  return {
    startTime: toLocal(ev?.start_time),
    endTime: toLocal(ev?.end_time),
    timezone: tz,
    status: ev?.status ?? "scheduled",
    joinMode: ev?.join_mode ?? "free",
    externalParticipationUrl: str(ev?.external_participation_url),
    maximumAttendeeCapacity: numStr(ev?.maximum_attendee_capacity),
    attendeesVisibility: ev?.attendees_visibility ?? "organizers",
    categories: ev?.categories ?? [],
    locations: (ev?.locations ?? []).map((l) => {
      // §9.2 read shape: `address` is a nested object (structured
      // parts + freeform `text`), not the flat §9.1 input fields. A
      // bare string flattens into `addressText`.
      const raw = l.address;
      const a = raw && typeof raw === "object" ? raw : {};
      return {
        kind: l.type === "virtual" ? ("virtual" as const) : ("place" as const),
        name: str(l.name),
        url: str(l.url),
        streetAddress: str(a.street),
        locality: str(a.locality),
        region: str(a.region),
        postalCode: str(a.postal_code),
        country: str(a.country),
        addressText: str(typeof raw === "string" ? raw : a.text),
        latitude: numStr(l.latitude),
        longitude: numStr(l.longitude),
      };
    }),
    bannerMediaId: ev?.banner?.id ?? null,
    flyerMediaId: ev?.flyer?.id ?? null,
    // Invitees are direct-only — a wider-visibility event can't carry
    // them, so a stale stored list must not wedge the edit.
    invitees: s.visibility === "direct" ? (ev?.invitees ?? []) : [],
  };
}

/** `EventDraft` → the §9.1 `event` wire block (snake_case; capacity
 * and coordinates are real JSON numbers, entity ids stay strings —
 * snowflakes exceed `Number.MAX_SAFE_INTEGER`). */
function eventPayload(ev: EventDraft) {
  const str = (v: string) => {
    const t = v.trim();
    return t === "" ? undefined : t;
  };
  const num = (v: string) => {
    const n = Number(v);
    return v.trim() === "" || !Number.isFinite(n) ? undefined : n;
  };
  const local = (v: string) =>
    v ? (zonedLocalToRfc3339(v, ev.timezone) ?? undefined) : undefined;
  return {
    start_time: local(ev.startTime),
    end_time: local(ev.endTime),
    timezone: ev.timezone || undefined,
    status: ev.status || undefined,
    join_mode: ev.joinMode || undefined,
    external_participation_url: str(ev.externalParticipationUrl),
    maximum_attendee_capacity: num(ev.maximumAttendeeCapacity),
    attendees_visibility: ev.attendeesVisibility || undefined,
    categories: ev.categories,
    locations: ev.locations.map((l) => ({
      type: l.kind,
      name: str(l.name),
      url: str(l.url),
      street_address: str(l.streetAddress),
      locality: str(l.locality),
      region: str(l.region),
      postal_code: str(l.postalCode),
      country: str(l.country),
      address_text: str(l.addressText),
      latitude: num(l.latitude),
      longitude: num(l.longitude),
    })),
    banner_media_id: ev.bannerMediaId ?? undefined,
    flyer_media_id: ev.flyerMediaId ?? undefined,
    invitees: ev.invitees,
  };
}

// Unicode picks insert the literal character; custom emoji insert
// their `:shortcode:` (resolved to an image at render time).
function insertEmoji(emoji: EmojiSelection) {
  const el = textarea.value;
  const insert = emoji.kind === "unicode" ? emoji.value : `:${emoji.value}:`;
  const start = el?.selectionStart ?? d.value.text.length;
  const end = el?.selectionEnd ?? start;
  compose.update({
    text: d.value.text.slice(0, start) + insert + d.value.text.slice(end),
  });
  emojiOpen.value = false;
  void nextTick(() => {
    const pos = start + insert.length;
    el?.focus();
    el?.setSelectionRange(pos, pos);
  });
}

// --- inline autocomplete (@mention, :emoji, #hashtag) ---------------
// A trigger char at a word boundary (start of text or after a
// separator) opens a token scan before the caret; picking a row
// replaces trigger + token with the row's `insert` text. `@`/`#`
// query the search endpoint (debounced); `:` filters the uploaded
// emoji plus the named unicode set entirely locally.
const MENTION_RE = /(?:^|[\s([{"'])@([A-Za-z0-9_.]+(?:@[A-Za-z0-9_.-]*)?)$/;
const GROUP_RE = /(?:^|[\s([{"'])!([A-Za-z0-9_.]+(?:@[A-Za-z0-9_.-]*)?)$/;
const EMOJI_RE = /(?:^|[\s([{"']):([A-Za-z0-9_+-]*)$/;
const HASHTAG_RE = /(?:^|[\s([{"'])#([\p{L}\p{N}_]*)$/u;

type AcKind = "mention" | "group" | "emoji" | "hashtag";
const acKind = ref<AcKind | null>(null);
const acToken = ref<{ start: number; token: string } | null>(null);
const acItems = ref<AcItem[]>([]);
const acActive = ref(0);
// Escape suppresses the dropdown until the token changes — otherwise
// the next caret-scan (any keyup) would reopen it.
const acDismissed = ref("");
// The instance's custom emoji, lazily fetched on the first `:` token
// (the picker dialog fetches its own copy).
const emojiList = ref<CustomEmoji[] | null>(null);
let emojiLoading = false;
let acSeq = 0;
let acTimer: ReturnType<typeof setTimeout> | undefined;

const accountItem = (a: Account): AcItem => ({
  id: a.id,
  insert: `@${a.acct} `,
  img: a.avatar,
  label: a.display_name || a.username,
  labelEmojis: a.emojis,
  detail: `@${a.acct}`,
});

const groupItem = (a: Account): AcItem => ({
  id: `g:${a.id}`,
  insert: `!${a.acct} `,
  img: a.avatar,
  label: a.display_name || a.username,
  labelEmojis: a.emojis,
  detail: `!${a.acct}`,
  badge: t("search.channel"),
});

async function ensureEmojiList() {
  if (emojiList.value !== null) return;
  if (emojiLoading) return;
  emojiLoading = true;
  try {
    emojiList.value = (await customEmojis()).filter((e) => e.visible_in_picker);
  } catch {
    emojiList.value = [];
  } finally {
    emojiLoading = false;
  }
}

/** `:` token → custom shortcodes + named unicode emoji. Prefix
 * matches rank above substring hits, custom before unicode; the row
 * itself carries the text to insert (`:code:` vs the char). */
function emojiMatches(token: string): AcItem[] {
  const q = token.toLowerCase();
  if (!q) return [];
  const starts: AcItem[] = [];
  const contains: AcItem[] = [];
  for (const e of emojiList.value ?? []) {
    const code = e.shortcode.toLowerCase();
    if (!code.includes(q)) continue;
    (code.startsWith(q) ? starts : contains).push({
      id: `e:${e.shortcode}`,
      insert: `:${e.shortcode}:`,
      img: e.url,
      label: `:${e.shortcode}:`,
    });
  }
  for (const n of NAMED_UNICODE_EMOJIS) {
    if (!n.name.includes(q)) continue;
    (n.name.startsWith(q) ? starts : contains).push({
      id: `u:${n.name}`,
      insert: n.emoji,
      glyph: n.emoji,
      label: `:${n.name}:`,
    });
  }
  return [...starts, ...contains].slice(0, 8);
}

function closeAc() {
  acKind.value = null;
  acToken.value = null;
  acItems.value = [];
  clearTimeout(acTimer);
}

/** Re-scan the text before the caret for a trigger token; dispatches
 * to the matching fetcher. Called on input, click and keyup so caret
 * moves without edits still update or dismiss the list. */
function updateAutocomplete() {
  const el = textarea.value;
  if (!el) return;
  const caret = el.selectionStart ?? d.value.text.length;
  const before = d.value.text.slice(0, caret);
  const m = before.match(MENTION_RE);
  const g = before.match(GROUP_RE);
  const e = before.match(EMOJI_RE);
  const h = before.match(HASHTAG_RE);
  const hit: { kind: AcKind; token: string } | null = m
    ? { kind: "mention", token: m[1] }
    : g
      ? { kind: "group", token: g[1] }
      : e
        ? { kind: "emoji", token: e[1] }
        : h
          ? { kind: "hashtag", token: h[1] }
          : null;
  if (!hit || acDismissed.value === `${caret}:${hit.kind}:${hit.token}`) {
    if (!hit) closeAc();
    return;
  }
  const start = caret - hit.token.length - 1;
  // An unchanged token (arrow keys, clicks inside it) keeps the
  // current list and highlight — no refetch.
  if (
    acKind.value === hit.kind &&
    acToken.value?.start === start &&
    acToken.value.token === hit.token
  )
    return;
  acDismissed.value = "";
  acKind.value = hit.kind;
  acToken.value = { start, token: hit.token };
  acActive.value = 0;
  const seq = ++acSeq;
  clearTimeout(acTimer);
  if (hit.kind === "emoji") {
    // Local matching is instant; the lazy custom-emoji fetch repaints
    // the list once it lands (if the token is still live).
    void ensureEmojiList().then(() => {
      if (seq === acSeq && acToken.value)
        acItems.value = emojiMatches(acToken.value.token);
    });
    acItems.value = emojiMatches(hit.token);
    return;
  }
  // Bare `#`/`!` — nothing to query yet.
  if (hit.token === "") {
    acItems.value = [];
    return;
  }
  acTimer = setTimeout(async () => {
    try {
      const res = await search(
        hit.kind === "mention"
          ? { q: hit.token, type: "accounts", limit: 6 }
          : hit.kind === "group"
            ? // The sigil stays in the query: the backend uses it to
              // prefer exact group resolution, then ranks group actors.
              { q: `!${hit.token}`, type: "accounts", limit: 6 }
            : { q: hit.token, type: "hashtags", limit: 6 },
      );
      // A later keystroke made this response stale — drop it.
      if (seq !== acSeq) return;
      acItems.value =
        hit.kind === "mention"
          ? res.accounts.map(accountItem)
          : hit.kind === "group"
            ? res.accounts.filter((a) => a.group).map(groupItem)
            : res.hashtags.map((t) => ({
                id: `#${t.name}`,
                insert: `#${t.name} `,
                label: `#${t.name}`,
              }));
    } catch {
      if (seq === acSeq) acItems.value = [];
    }
  }, 200);
}

function pickAc(item: AcItem) {
  const tk = acToken.value;
  if (!tk) return;
  const end = tk.start + tk.token.length + 1;
  // A group mention picked for a top-level draft is a channel target,
  // not a decorative mention. Replies are excluded because the backend
  // deliberately leaves those mentions untargeted.
  const groupPick =
    item.id.startsWith("g:") && !d.value.inReplyToId && !editId.value
      ? {
          groupId: item.id.slice(2),
          groupAcct: (item.detail ?? "").replace(/^!/, "").trim(),
          visibility: "private" as StatusVisibility,
          groupAudience: "community" as GroupAudience,
          postType: "note",
        }
      : {};
  compose.update({
    text:
      d.value.text.slice(0, tk.start) + item.insert + d.value.text.slice(end),
    ...groupPick,
  });
  closeAc();
  void nextTick(() => {
    const pos = tk.start + item.insert.length;
    textarea.value?.focus();
    textarea.value?.setSelectionRange(pos, pos);
  });
}

const acLabel = computed(() =>
  acKind.value === "mention"
    ? t("compose.mentionSuggestions")
    : acKind.value === "group"
      ? t("compose.groupSuggestions")
      : acKind.value === "emoji"
        ? t("compose.emojiSuggestions")
        : t("compose.hashtagSuggestions"),
);

/** Textarea keydown: Ctrl/Cmd+Enter submits; while the suggestion
 * list is open, arrows/Tab/Enter/Escape are consumed for navigation.
 * Everything else (plain Enter → newline) passes through. */
function onTextKeydown(e: KeyboardEvent) {
  if ((e.ctrlKey || e.metaKey) && e.key === "Enter") {
    e.preventDefault();
    void submit();
    return;
  }
  if (!acItems.value.length) return;
  if (e.key === "ArrowDown" || e.key === "ArrowUp") {
    e.preventDefault();
    const n = acItems.value.length;
    acActive.value =
      (acActive.value + (e.key === "ArrowDown" ? 1 : -1) + n) % n;
  } else if ((e.key === "Tab" && !e.shiftKey) || e.key === "Enter") {
    e.preventDefault();
    const item = acItems.value[acActive.value];
    if (item) pickAc(item);
  } else if (e.key === "Escape") {
    e.preventDefault();
    const tk = acToken.value;
    if (tk)
      acDismissed.value = `${tk.start + tk.token.length + 1}:${acKind.value}:${tk.token}`;
    closeAc();
  }
}

async function submit() {
  if (!canPost.value) return;
  // `schedulePast` computes over non-reactive `Date.now()` — the
  // picked time may have passed while the page sat open. Re-check.
  if (scheduledIsPast()) {
    error.value = t("compose.schedulePast");
    return;
  }
  posting.value = true;
  error.value = "";
  try {
    const body = {
      status: d.value.text,
      content_type: d.value.contentType,
      // A thread composer can never leave the conversation — pin the
      // wire value even if the draft somehow drifted.
      visibility: props.direct ? "direct" : d.value.visibility,
      language: d.value.language || undefined,
      sensitive: d.value.sensitive || d.value.cwEnabled,
      spoiler_text: d.value.cwEnabled ? d.value.spoilerText : undefined,
      in_reply_to_id:
        editId.value || isEvent.value
          ? undefined
          : (d.value.inReplyToId ?? undefined),
      media_ids: media.value.length ? media.value.map((m) => m.id) : undefined,
      poll: d.value.poll
        ? {
            options: d.value.poll.options.filter((o) => o.trim()),
            expires_in: d.value.poll.expiresIn,
            multiple: d.value.poll.multiple,
            hide_totals: d.value.poll.hideTotals,
          }
        : undefined,
      quote_id: d.value.quoteId ?? undefined,
      quote_policy: isDirect.value ? undefined : selectedQuotePolicy.value,
      reply_policy: isDirect.value ? undefined : selectedReplyPolicy.value,
      // The draft invariant already drops the channel target when the
      // visibility becomes `direct`; the `isDirect` guard also covers a
      // thread composer pinned to DM (`props.direct`), where the draft
      // visibility itself never flips.
      group_id:
        editId.value || isDirect.value
          ? undefined
          : (d.value.groupId ?? undefined),
      group_audience:
        !isDirect.value &&
        isGroupTarget.value &&
        (d.value.visibility === "private" || d.value.visibility === "local")
          ? (d.value.groupAudience ?? "community")
          : undefined,
      scheduled_at: d.value.scheduledAt ?? undefined,
      post_type: d.value.postType,
      title:
        isArticle.value || isEvent.value || isGroupTarget.value
          ? d.value.title.trim() || undefined
          : undefined,
      summary: isArticle.value ? d.value.summary.trim() : undefined,
      cover_media_id: isArticle.value
        ? (d.value.coverMediaId ?? undefined)
        : undefined,
      event:
        isEvent.value && d.value.event
          ? {
              ...eventPayload(d.value.event),
              // Invitees are direct-only; a wider-visibility save
              // clears the list (the picker is hidden, so the draft
              // can't express "keep but don't show").
              invitees:
                (props.direct ? "direct" : d.value.visibility) === "direct"
                  ? d.value.event.invitees
                  : [],
            }
          : undefined,
    };
    const sig = JSON.stringify(body);
    if (sig !== idemBody) {
      idemBody = sig;
      idemKey.value = crypto.randomUUID();
    }
    let created: Status | ScheduledStatus;
    if (editId.value) {
      created = await editStatus(editId.value, body);
      // The edited row is replaced in place wherever it is displayed —
      // an edit must not reorder it to the top of a feed.
      timelines.replace(created as Status);
      // Same confirmation as a fresh post — the "Open" action jumps
      // straight to the edited status.
      toasts.push({
        text: t("compose.updated"),
        kind: "success",
        action: t("ui.open"),
        to: `/statuses/${created.id}`,
      });
    } else {
      created = await createStatus(body, idemKey.value);
      if (!d.value.scheduledAt) {
        // `scheduled_at` was unset → the response is a `Status`.
        // Surface it immediately in every timeline it belongs to —
        // home (own posts) plus public/tag feeds for public posts.
        const s = created as Status;
        timelines.prepend("home", s);
        if (s.visibility === "public") {
          timelines.prepend("public", s);
          timelines.prepend("public:local", s);
          for (const key of Object.keys(timelines.timelines)) {
            if (
              key.startsWith("hashtag:") &&
              s.tags.some(
                (tag) => tag.name.toLowerCase() === key.slice(8).toLowerCase(),
              )
            ) {
              timelines.prepend(key, s);
            }
          }
        }
        // Mastodon-style confirmation: a transient toast whose "Open"
        // action jumps straight to the new post.
        toasts.push({
          text: t("compose.posted"),
          kind: "success",
          action: t("ui.open"),
          to: `/statuses/${s.id}`,
        });
      } else {
        done.value = t("compose.scheduled");
      }
    }
    const wasEdit = editId.value !== null;
    // A posted draft leaves the drafts list — it's been sent.
    if (d.value.refId) compose.removeDraft(d.value.refId);
    compose.reset();
    media.value = [];
    editId.value = null;
    scheduleOpen.value = false;
    altEditing.value = null;
    idemBody = "";
    idemKey.value = crypto.randomUUID();
    // Editing parked the previous draft — hand it back.
    if (wasEdit) compose.unstash();
  } catch (e) {
    error.value = e instanceof ApiError ? e.message : String(e);
  } finally {
    posting.value = false;
  }
}
</script>

<template>
  <div class="compose" data-testid="compose">
    <div class="compose__top">
      <div v-if="banner" class="compose__banner">
        <span>{{ banner }}</span>
        <button
          type="button"
          class="compose__banner-x"
          @click="compose.reset()"
        >
          {{ t("compose.cancelContext") }}
        </button>
      </div>

      <div
        v-if="d.groupAcct"
        class="compose__channel"
        data-testid="channel-chip"
      >
        <span>{{
          t("compose.channelChip", { group: `!${d.groupAcct}` })
        }}</span>
        <button
          v-if="!editId"
          type="button"
          class="compose__banner-x"
          :aria-label="t('compose.channelRemove')"
          @click="compose.clearGroup()"
        >
          ×
        </button>
      </div>

      <div v-if="isGroupTarget" class="compose__group-title">
        <input
          :value="d.title"
          class="compose__title"
          :placeholder="t('compose.threadTitlePlaceholder')"
          :maxlength="TITLE_MAX"
          :aria-label="t('compose.threadTitle')"
          data-testid="thread-title"
          @input="
            compose.update({
              title: ($event.target as HTMLInputElement).value,
            })
          "
        />
      </div>

      <div v-if="d.cwEnabled" class="compose__cw">
        <input
          :value="d.spoilerText"
          class="compose__cw-input"
          :placeholder="
            isGroupTarget
              ? t('compose.threadTitleCwPlaceholder')
              : t('compose.cwPlaceholder')
          "
          @input="
            compose.update({
              spoilerText: ($event.target as HTMLInputElement).value,
            })
          "
        />
        <p v-if="groupTitleHint" class="compose__hint">{{ groupTitleHint }}</p>
      </div>

      <template v-if="isArticle">
        <input
          :value="d.title"
          class="compose__title"
          :placeholder="t('compose.titlePlaceholder')"
          :maxlength="TITLE_MAX"
          :aria-label="t('compose.articleTitle')"
          data-testid="article-title"
          @input="
            compose.update({
              title: ($event.target as HTMLInputElement).value,
            })
          "
        />
        <textarea
          :value="d.summary"
          class="compose__summary"
          rows="2"
          :placeholder="t('compose.summaryPlaceholder')"
          :maxlength="SUMMARY_MAX"
          :aria-label="t('compose.summary')"
          data-testid="article-summary"
          @input="
            compose.update({
              summary: ($event.target as HTMLTextAreaElement).value,
            })
          "
        />
      </template>

      <div class="compose__text-wrap">
        <textarea
          ref="textarea"
          :value="d.text"
          class="compose__text"
          :placeholder="t('compose.placeholder')"
          rows="5"
          data-testid="compose-text"
          role="combobox"
          :aria-expanded="acItems.length > 0"
          aria-controls="text-ac"
          :aria-activedescendant="
            acItems.length ? `text-ac-opt-${acItems[acActive]?.id}` : undefined
          "
          @input="
            compose.update({
              text: ($event.target as HTMLTextAreaElement).value,
            });
            updateAutocomplete();
          "
          @keydown="onTextKeydown"
          @keyup="updateAutocomplete"
          @click="updateAutocomplete"
          @blur="closeAc"
        />
        <TextAutocomplete
          v-if="acItems.length"
          :items="acItems"
          :active="acActive"
          :textarea="textarea"
          :label="acLabel"
          @select="pickAc"
        />
      </div>

      <div v-if="media.length" class="compose__media">
        <figure v-for="m in media" :key="m.id" class="compose__media-item">
          <img :src="m.preview_url ?? m.url" :alt="m.description ?? ''" />
          <button
            type="button"
            class="compose__alt"
            :title="t('compose.altEdit')"
            :aria-label="t('compose.altEdit')"
            data-testid="alt-edit"
            @click="openAlt(m)"
          >
            ALT
            <FontAwesomeIcon v-if="m.description" icon="check" />
          </button>
          <button
            v-if="isArticle && m.type === 'image'"
            type="button"
            class="compose__cover"
            :class="{ 'compose__cover--on': d.coverMediaId === m.id }"
            :title="t('compose.cover')"
            :aria-label="t('compose.cover')"
            :aria-pressed="d.coverMediaId === m.id"
            data-testid="cover-toggle"
            @click="toggleCover(m)"
          >
            {{ t("compose.cover") }}
          </button>
          <button
            type="button"
            class="compose__media-x"
            :aria-label="t('compose.mediaRemove')"
            @click="removeMedia(m)"
          >
            <FontAwesomeIcon icon="xmark" />
          </button>
        </figure>
      </div>

      <PollBuilder
        v-if="d.poll"
        :poll="d.poll"
        :max-options="limits.poll.maxOptions"
        :max-characters-per-option="limits.poll.maxCharactersPerOption"
        :min-expiration="limits.poll.minExpiration"
        :max-expiration="limits.poll.maxExpiration"
        @update="compose.update({ poll: $event })"
        @remove="compose.update({ poll: null })"
      />

      <EventBuilder
        v-if="isEvent && d.event"
        :event="d.event"
        :title="d.title"
        :visibility="d.visibility"
        :media="media"
        :editing="Boolean(editId)"
        @update="compose.update({ event: $event })"
        @update-title="compose.update({ title: $event })"
        @remove="toggleEvent"
      />
    </div>

    <div class="compose__bottom">
      <div class="compose__toolbar">
        <button
          type="button"
          class="compose__ctl"
          :class="{ 'compose__ctl--on': isGroupTarget }"
          :aria-label="t('compose.channel')"
          :title="t('compose.channel')"
          :disabled="Boolean(editId) || Boolean(d.inReplyToId) || isDirect"
          data-testid="channel-picker"
          @click="openChannelPicker"
        >
          <FontAwesomeIcon icon="users" />
        </button>
        <label
          class="compose__ctl"
          :title="t('compose.addMedia')"
          :aria-label="t('compose.addMedia')"
        >
          <FontAwesomeIcon icon="image" />
          <input
            type="file"
            multiple
            accept="image/*,video/*,audio/*"
            class="compose__file-input"
            data-testid="media-input"
            @change="onFiles"
          />
        </label>
        <button
          type="button"
          class="compose__ctl"
          :class="{ 'compose__ctl--on': d.poll }"
          :aria-label="t('compose.pollAdd')"
          :disabled="media.length > 0 || isArticle || isEvent || isGroupTarget"
          :title="
            isArticle
              ? t('compose.pollArticleHint')
              : isEvent
                ? t('compose.pollEventHint')
                : t('compose.pollAdd')
          "
          data-testid="poll-toggle"
          @click="togglePoll"
        >
          <FontAwesomeIcon icon="square-poll-vertical" />
        </button>
        <button
          v-if="eventsEnabled && !isGroupTarget"
          type="button"
          class="compose__ctl"
          :class="{ 'compose__ctl--on': isEvent }"
          :aria-label="t('compose.event')"
          :disabled="isArticle"
          :title="
            isArticle ? t('compose.eventArticleHint') : t('compose.event')
          "
          data-testid="event-toggle"
          @click="toggleEvent"
        >
          <FontAwesomeIcon icon="calendar-days" />
        </button>
        <span class="compose__emoji-wrap">
          <button
            type="button"
            class="compose__ctl"
            :class="{ 'compose__ctl--on': emojiOpen }"
            :title="t('compose.emoji')"
            :aria-label="t('compose.emoji')"
            @click="emojiOpen = !emojiOpen"
          >
            <FontAwesomeIcon :icon="['far', 'face-smile']" />
          </button>
          <EmojiPicker v-if="emojiOpen" @select="insertEmoji" />
        </span>
        <button
          type="button"
          class="compose__ctl compose__ctl--text"
          :class="{ 'compose__ctl--on': d.cwEnabled }"
          :aria-pressed="d.cwEnabled"
          :aria-label="t('compose.cw')"
          :title="t('compose.cw')"
          @click="
            compose.update({
              cwEnabled: !d.cwEnabled,
              spoilerText: d.spoilerText,
            })
          "
        >
          CW
        </button>
        <button
          type="button"
          class="compose__ctl"
          :class="{ 'compose__ctl--on': d.sensitive }"
          :aria-pressed="d.sensitive"
          :aria-label="t('compose.sensitive')"
          :title="t('compose.sensitive')"
          @click="compose.update({ sensitive: !d.sensitive })"
        >
          <FontAwesomeIcon icon="triangle-exclamation" />
        </button>
        <button
          type="button"
          class="compose__ctl"
          :class="{ 'compose__ctl--on': scheduleVisible }"
          :aria-pressed="scheduleVisible"
          :aria-label="t('compose.schedule')"
          :title="t('compose.schedule')"
          data-testid="schedule-toggle"
          @click="toggleSchedule"
        >
          <FontAwesomeIcon icon="clock" />
        </button>

        <span
          class="compose__counter"
          :class="{ 'compose__counter--over': overLimit }"
          data-testid="counter"
          >{{ charLen }} / {{ maxChars }}</span
        >
        <span v-if="overLimit" class="compose__over">{{
          t("compose.overLimit")
        }}</span>
        <Button
          type="button"
          :loading="posting"
          :disabled="!canPost"
          data-testid="post"
          @click="submit"
        >
          <FontAwesomeIcon icon="paper-plane" />
          {{ d.scheduledAt ? t("compose.schedule") : t("compose.post") }}
        </Button>
      </div>

      <div class="compose__options">
        <span v-if="isDirect" class="compose__field">
          <span class="compose__field-text">{{ t("compose.visibility") }}</span>
          <span class="compose__private">
            <FontAwesomeIcon icon="lock" />
            {{ t("compose.vis_direct") }}
          </span>
        </span>
        <label v-else class="compose__field">
          <span class="compose__field-text">{{ t("compose.visibility") }}</span>
          <span class="compose__select">
            <select
              :value="d.visibility"
              :aria-label="t('compose.visibility')"
              :title="t('compose.visibility')"
              data-testid="visibility"
              @change="
                compose.update({
                  visibility: ($event.target as HTMLSelectElement)
                    .value as StatusVisibility,
                })
              "
            >
              <option v-for="v in visibilityOptions" :key="v" :value="v">
                {{ VISIBILITY_OPTION_ICONS[v] }} {{ t(`compose.vis_${v}`) }}
              </option>
            </select>
            <FontAwesomeIcon
              icon="chevron-down"
              class="compose__select-caret"
            />
          </span>
        </label>
        <label v-if="!isDirect" class="compose__field">
          <span class="compose__field-text">{{
            t("compose.quotePolicy")
          }}</span>
          <span class="compose__select">
            <select
              :value="selectedQuotePolicy"
              :aria-label="t('compose.quotePolicy')"
              :title="t('compose.quotePolicy')"
              data-testid="quote-policy"
              @change="
                compose.update({
                  quotePolicy: ($event.target as HTMLSelectElement)
                    .value as QuotePolicy,
                })
              "
            >
              <option
                v-for="policy in QUOTE_POLICIES"
                :key="policy"
                :value="policy"
              >
                {{ t(`compose.quote_${policy}`) }}
              </option>
            </select>
            <FontAwesomeIcon
              icon="chevron-down"
              class="compose__select-caret"
            />
          </span>
        </label>
        <label v-if="!isDirect" class="compose__field">
          <span class="compose__field-text">{{
            t("compose.replyPolicy")
          }}</span>
          <span class="compose__select">
            <select
              :value="selectedReplyPolicy"
              :aria-label="t('compose.replyPolicy')"
              :title="t('compose.replyPolicy')"
              data-testid="reply-policy"
              @change="
                compose.update({
                  replyPolicy: ($event.target as HTMLSelectElement)
                    .value as QuotePolicy,
                })
              "
            >
              <option
                v-for="policy in QUOTE_POLICIES"
                :key="policy"
                :value="policy"
              >
                {{ t(`compose.quote_${policy}`) }}
              </option>
            </select>
            <FontAwesomeIcon
              icon="chevron-down"
              class="compose__select-caret"
            />
          </span>
        </label>
        <label v-if="groupAudienceVisible" class="compose__field">
          <span class="compose__field-text">{{
            t("compose.groupAudience")
          }}</span>
          <span class="compose__select">
            <select
              :value="d.groupAudience ?? 'community'"
              :aria-label="t('compose.groupAudience')"
              :title="t('compose.groupAudience')"
              data-testid="group-audience"
              @change="
                compose.update({
                  groupAudience: ($event.target as HTMLSelectElement)
                    .value as GroupAudience,
                })
              "
            >
              <option v-for="a in groupAudienceOptions" :key="a" :value="a">
                {{ t(groupAudienceLabel(a)) }}
              </option>
            </select>
            <FontAwesomeIcon
              icon="chevron-down"
              class="compose__select-caret"
            />
          </span>
        </label>
        <label class="compose__field">
          <span class="compose__field-text">{{ t("compose.language") }}</span>
          <span class="compose__select">
            <select
              :value="d.language ?? ''"
              :aria-label="t('compose.language')"
              :title="t('compose.language')"
              @change="
                compose.update({
                  language: ($event.target as HTMLSelectElement).value || null,
                })
              "
            >
              <option v-for="l in LANGUAGES" :key="l.code" :value="l.code">
                {{ l.label.startsWith("compose.") ? t(l.label) : l.label }}
              </option>
            </select>
            <FontAwesomeIcon
              icon="chevron-down"
              class="compose__select-caret"
            />
          </span>
        </label>
        <label class="compose__field">
          <span class="compose__field-text">{{ t("compose.postType") }}</span>
          <span class="compose__select">
            <select
              :value="d.postType"
              :aria-label="t('compose.postType')"
              :title="t('compose.postType')"
              data-testid="post-type"
              @change="
                (() => {
                  const v = ($event.target as HTMLSelectElement).value;
                  if (v === 'article') {
                    // Articles can't carry polls or events.
                    compose.update({
                      postType: v,
                      poll: null,
                      event: null,
                    });
                  } else if (v === 'event') {
                    compose.update({
                      postType: v,
                      poll: null,
                      event: d.event ?? {
                        ...emptyEventDraft(),
                        timezone: browserTimeZone(),
                      },
                    });
                  } else {
                    compose.update({
                      postType: v,
                      title: '',
                      summary: '',
                      coverMediaId: null,
                      event: null,
                    });
                  }
                })()
              "
            >
              <option v-for="pt in postTypeOptions" :key="pt" :value="pt">
                {{ POST_TYPE_OPTION_ICONS[pt] }}
                {{ t(`compose.postType_${pt}`) }}
              </option>
            </select>
            <FontAwesomeIcon
              icon="chevron-down"
              class="compose__select-caret"
            />
          </span>
        </label>
        <label class="compose__field">
          <span class="compose__field-text">{{
            t("compose.contentType")
          }}</span>
          <span class="compose__select">
            <select
              :value="d.contentType"
              :aria-label="t('compose.contentType')"
              :title="t('compose.contentType')"
              @change="
                compose.update({
                  contentType: ($event.target as HTMLSelectElement).value,
                })
              "
            >
              <option v-for="ct in CONTENT_TYPES" :key="ct" :value="ct">
                {{ ct }}
              </option>
            </select>
            <FontAwesomeIcon
              icon="chevron-down"
              class="compose__select-caret"
            />
          </span>
        </label>

        <div v-if="scheduleVisible" class="compose__schedule">
          <label>
            {{ t("compose.scheduleAt") }}
            <input
              type="datetime-local"
              :value="d.scheduledAt?.slice(0, 16) ?? ''"
              :min="minLocal()"
              @change="
                compose.update({
                  scheduledAt: ($event.target as HTMLInputElement).value
                    ? new Date(
                        ($event.target as HTMLInputElement).value,
                      ).toISOString()
                    : null,
                })
              "
            />
          </label>
          <p v-if="schedulePast" class="compose__error">
            {{ t("compose.schedulePast") }}
          </p>
        </div>
      </div>

      <p v-if="done" class="compose__done">{{ done }}</p>
      <p v-if="error" class="compose__error">{{ error }}</p>
    </div>

    <Modal
      v-if="channelOpen"
      :title="t('compose.channelPickerTitle')"
      @close="channelOpen = false"
    >
      <input
        :value="channelQuery"
        class="channel-list__search"
        type="search"
        :placeholder="t('compose.channelSearchPlaceholder')"
        :aria-label="t('compose.channelSearchPlaceholder')"
        data-testid="channel-search"
        @input="onChannelQuery(($event.target as HTMLInputElement).value)"
      />
      <p v-if="channelError" class="compose__error" role="alert">
        {{ channelError }}
      </p>
      <div v-else-if="channelLoading" role="status">
        {{ t("common.loading") }}
      </div>
      <p v-else-if="!channelGroups.length">{{ t("compose.channelEmpty") }}</p>
      <ul v-else class="channel-list">
        <li v-for="group in channelGroups" :key="group.id">
          <button
            type="button"
            class="channel-list__row"
            @click="pickChannel(group)"
          >
            <span class="channel-list__name">{{
              group.display_name || group.username
            }}</span>
            <span class="channel-list__acct">!{{ group.acct }}</span>
          </button>
        </li>
      </ul>
    </Modal>

    <Modal v-if="altEditing" :title="t('status.altText')" @close="closeAlt">
      <div class="altmodal">
        <img
          :src="altEditing.preview_url ?? altEditing.url"
          :alt="altDraft"
          class="altmodal__img"
        />
        <textarea
          ref="altTextarea"
          v-model="altDraft"
          class="altmodal__text"
          rows="6"
          :maxlength="ALT_MAX"
          :placeholder="t('compose.altPlaceholder')"
          data-testid="alt-text"
        />
        <span class="altmodal__count">
          {{ altDraft.length }} / {{ ALT_MAX }}
        </span>
        <p v-if="altError" class="compose__error">{{ altError }}</p>
      </div>
      <template #footer>
        <Button variant="secondary" @click="closeAlt">
          {{ t("ui.cancel") }}
        </Button>
        <Button :loading="altSaving" data-testid="alt-save" @click="saveAlt">
          {{ t("ui.save") }}
        </Button>
      </template>
    </Modal>
  </div>
</template>

<style scoped>
/* The box fills whatever height its host gives it — ComposePage
   assigns a viewport fraction, embedded contexts (inline reply,
   quote modal, thread) let it size to content. The top region takes
   all free space and scrolls when it overflows, so the controls can
   never be pushed or clipped out of view. */
.compose {
  height: 100%;
  min-height: 0;
  display: flex;
  flex-direction: column;
  gap: var(--space-3);
}
.compose__top {
  flex: 1 1 auto;
  min-height: 0;
  overflow-y: auto;
  display: flex;
  flex-direction: column;
  gap: var(--space-2);
}
.compose__banner {
  display: flex;
  justify-content: space-between;
  align-items: center;
  padding: var(--space-2) var(--space-3);
  background: var(--bg-sunken);
  border-radius: var(--radius-md);
  font-size: var(--text-sm);
}
.compose__banner-x {
  border: 0;
  background: none;
  color: var(--text-muted);
  cursor: pointer;
  font: inherit;
}
.compose__cw-input,
.compose__title,
.compose__summary,
.compose__text {
  width: 100%;
  padding: var(--space-3);
  border: 1px solid var(--border);
  border-radius: var(--radius-md);
  font: inherit;
  background: var(--bg);
  color: var(--text);
  resize: vertical;
}
.compose__text-wrap {
  position: relative;
  flex: 1 1 auto;
  display: flex;
  flex-direction: column;
  gap: var(--space-2);
}
.compose__text {
  flex: 1 1 auto;
  min-height: 4.5rem;
}
.compose__media {
  display: grid;
  grid-template-columns: repeat(auto-fill, minmax(8rem, 1fr));
  gap: var(--space-2);
}
.compose__media-item {
  margin: 0;
  position: relative;
}
.compose__media-item img {
  width: 100%;
  border-radius: var(--radius-md);
  display: block;
}
/* Mastodon-style ALT badge — opens the description modal. */
.compose__alt {
  position: absolute;
  inset-inline-start: var(--space-1);
  bottom: var(--space-1);
  display: inline-flex;
  align-items: center;
  gap: var(--space-1);
  border: 0;
  border-radius: var(--radius-sm);
  background: rgb(0 0 0 / 70%);
  color: #fff;
  font-size: var(--text-xs);
  font-weight: 700;
  letter-spacing: 0.05em;
  padding: var(--space-1) var(--space-2);
  cursor: pointer;
}
.compose__alt:hover {
  background: rgb(0 0 0 / 85%);
}
.altmodal__img {
  display: block;
  width: 100%;
  max-height: 40vh;
  object-fit: contain;
  border-radius: var(--radius-md);
  background: var(--bg-sunken);
}
.altmodal__text {
  width: 100%;
  margin-top: var(--space-3);
  padding: var(--space-3);
  border: 1px solid var(--border);
  border-radius: var(--radius-md);
  font: inherit;
  background: var(--bg);
  color: var(--text);
  resize: vertical;
}
.altmodal__count {
  display: block;
  margin-top: var(--space-1);
  text-align: end;
  color: var(--text-muted);
  font-size: var(--text-xs);
  font-variant-numeric: tabular-nums;
}
.compose__media-x {
  position: absolute;
  top: var(--space-1);
  right: var(--space-1);
  border: 0;
  border-radius: var(--radius-sm);
  background: rgb(0 0 0 / 70%);
  color: #fff;
  cursor: pointer;
}
/* Article cover pick — bottom-right counterpart of the ALT badge. */
.compose__cover {
  position: absolute;
  inset-inline-end: var(--space-1);
  bottom: var(--space-1);
  border: 0;
  border-radius: var(--radius-sm);
  background: rgb(0 0 0 / 70%);
  color: #fff;
  font-size: var(--text-xs);
  font-weight: 700;
  padding: var(--space-1) var(--space-2);
  cursor: pointer;
}
.compose__cover--on {
  background: var(--accent-link);
  color: #fff;
}
.compose__bottom {
  flex: 0 0 auto;
  display: flex;
  flex-direction: column;
  gap: var(--space-2);
}
.compose__toolbar {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: var(--space-1);
}
.compose__ctl {
  width: 2.25rem;
  height: 2.25rem;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  border: 0;
  border-radius: var(--radius-md);
  background: transparent;
  color: var(--text-muted);
  font-size: var(--text-base);
  cursor: pointer;
  transition:
    background-color var(--duration-fast) ease,
    color var(--duration-fast) ease;
}
.compose__ctl--text {
  font-size: var(--text-xs);
  font-weight: 700;
}
.compose__ctl:hover:not(:disabled) {
  background: var(--bg-sunken);
  color: var(--accent-link);
}
.compose__ctl--on {
  background: var(--accent-soft);
  color: var(--accent-link);
}
.compose__ctl:disabled {
  opacity: 0.5;
  cursor: not-allowed;
}
.compose__file-input {
  display: none;
}
.compose__emoji-wrap {
  position: relative;
  display: inline-flex;
}
.compose__counter {
  margin-inline-start: auto;
  margin-inline-end: var(--space-1);
  color: var(--text-muted);
  font-size: var(--text-sm);
  font-variant-numeric: tabular-nums;
}
.compose__options {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: var(--space-2) var(--space-3);
  font-size: var(--text-sm);
  color: var(--text-muted);
}
/* Caption-over-select field. Stacking keeps each control narrow, so
   the caption stays readable even on narrow viewports — and unlike a
   hover title, the caption is always visible (mobile has no hover). */
.compose__field {
  display: inline-flex;
  flex-direction: column;
  align-items: flex-start;
  gap: 2px;
  min-width: 0;
}
.compose__field-icon {
  color: var(--text-faint);
  font-size: var(--text-xs);
}
.compose__field-text {
  color: var(--text-faint);
  font-size: var(--text-xs);
  white-space: nowrap;
}
@media (max-width: 767px) {
  .compose__select select {
    max-width: 8rem;
  }
}
/* Static "Private" label standing in for the hidden visibility
   picker on DM drafts — same footprint as a select row. */
.compose__private {
  display: inline-flex;
  align-items: center;
  gap: var(--space-1);
  padding: var(--space-1) var(--space-2);
  color: var(--text-muted);
}
.compose__select {
  position: relative;
  display: inline-flex;
  align-items: center;
}
.compose__select select {
  appearance: none;
  border: 0;
  border-radius: var(--radius-md);
  background: transparent;
  color: var(--text-muted);
  padding: var(--space-1) var(--space-2);
  padding-inline-end: 1.5rem;
  font-size: var(--text-sm);
  cursor: pointer;
  max-width: 10rem;
}
.compose__select select:hover {
  background: var(--bg-sunken);
}
.compose__select-caret {
  position: absolute;
  inset-inline-end: var(--space-2);
  pointer-events: none;
  font-size: var(--text-xs);
}
.compose__schedule {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: var(--space-2);
}
.compose__schedule label {
  display: inline-flex;
  align-items: center;
  gap: var(--space-2);
}
.compose input[type="datetime-local"] {
  border: 1px solid var(--border);
  background: var(--bg);
  color: var(--text);
  border-radius: var(--radius-sm);
  padding: var(--space-1) var(--space-2);
  font: inherit;
  font-size: var(--text-sm);
}
.compose__counter--over,
.compose__over,
.compose__error {
  color: #c0392b;
}
.compose__error {
  margin: 0;
  font-size: var(--text-sm);
}
</style>
<style>
.compose__done {
  color: var(--accent-link);
  margin: 0;
  font-size: var(--text-sm);
}

.compose__channel {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: var(--space-2);
  margin-bottom: var(--space-2);
  padding: var(--space-1) var(--space-2);
  border: 1px solid var(--border);
  border-radius: var(--radius-md);
  color: var(--text-muted);
  font-size: var(--text-sm);
}
.compose__hint {
  margin: var(--space-1) 0 0;
  color: var(--text-muted);
  font-size: var(--text-sm);
}
.channel-list {
  list-style: none;
  margin: 0;
  padding: 0;
}
.channel-list__row {
  display: flex;
  width: 100%;
  justify-content: space-between;
  gap: var(--space-3);
  padding: var(--space-2);
  border: 0;
  border-bottom: 1px solid var(--border);
  background: transparent;
  color: inherit;
  cursor: pointer;
}
.channel-list__name {
  font-weight: 600;
}
.channel-list__acct {
  color: var(--text-muted);
}

.channel-list__search {
  width: 100%;
  box-sizing: border-box;
  margin-bottom: var(--space-2);
  padding: var(--space-2) var(--space-3);
  border: 1px solid var(--border);
  border-radius: var(--radius-md);
  background: var(--bg-raised);
  color: var(--text);
}
</style>

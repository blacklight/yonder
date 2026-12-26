<script setup lang="ts">
import { computed, onMounted, ref } from "vue";
import { useI18n } from "vue-i18n";
import {
  bookmark,
  downvote,
  favourite,
  reblog,
  unbookmark,
  undownvote,
  unfavourite,
  unreblog,
} from "@/api/statuses";
import { FontAwesomeIcon } from "@/icons";
import { useAuthStore } from "@/stores/auth";
import { useInstanceStore } from "@/stores/instance";
import SaveSheet from "./SaveSheet.vue";
import type { Status } from "@/api/entities";

const props = defineProps<{ status: Status }>();
const emit = defineEmits<{
  reply: [status: Status];
  quote: [status: Status];
  react: [status: Status];
}>();
const { t } = useI18n();
const auth = useAuthStore();
const instance = useInstanceStore();
const busy = ref(false);
const actionError = ref<string | null>(null);
const saveOpen = ref(false);

// The backend resolves quote eligibility viewer-side via the
// Mastodon-4.5 `quote_approval.current_user` summary. A blocked quote
// keeps the button visible but grayed: clicking explains instead of
// opening the composer, so the affordance stays discoverable and the
// reason reaches mobile users, where hover titles don't exist.
// `unknown` (remote posts) stays actionable — the outbound quote
// request flow decides.
const quoteBlocked = computed(
  () => props.status.quote_approval?.current_user === "denied",
);
function quoteClicked() {
  if (quoteBlocked.value) {
    actionError.value = t("status.quoteNotAllowed");
    return;
  }
  emit("quote", props.status);
}

// The backend resolves reply eligibility viewer-side via the
// GoToSocial-shaped `interaction_policy.can_reply` block. `["public"]`
// allows (the author's own post arrives as `public` too); `["author"]`
// denies. Same UX as the quote button: grayed but clickable, the click
// explains. Absent (remote posts, policy not parsed) stays actionable.
const replyBlocked = computed(
  () =>
    props.status.interaction_policy?.can_reply.automatic_approval.includes(
      "public",
    ) === false,
);
function replyClicked() {
  if (replyBlocked.value) {
    actionError.value = t("status.replyNotAllowed");
    return;
  }
  emit("reply", props.status);
}

onMounted(() => {
  // Every card shares the store's single instance fetch; the flag
  // decides whether bookmarking is direct or opens the save sheet.
  void instance.ensure();
});

function bookmarkClicked() {
  if (!auth.isLoggedIn || busy.value) return;
  if (instance.collectionsEnabled) {
    saveOpen.value = true;
    return;
  }
  void toggle("bookmarked", null, bookmark, unbookmark);
}

// Optimistic toggle: flip the flag/counter locally, roll back on
// failure. `st` aliases the timeline store's reactive entity, so
// writes through it update every card sharing the row.
async function toggle(
  flag: "favourited" | "reblogged" | "bookmarked",
  // Mastodon has no bookmarks_count — `null` flips the flag only.
  count: "favourites_count" | "reblogs_count" | null,
  on: (id: string) => Promise<unknown>,
  off: (id: string) => Promise<unknown>,
) {
  if (busy.value) return;
  busy.value = true;
  actionError.value = null;
  const st = props.status;
  const was = st[flag];
  st[flag] = !was;
  if (count !== null) {
    st[count] += was ? -1 : 1;
  }
  try {
    await (was ? off : on)(st.id);
  } catch (e) {
    st[flag] = was;
    if (count !== null) {
      st[count] += was ? 1 : -1;
    }
    actionError.value = e instanceof Error ? e.message : String(e);
  } finally {
    busy.value = false;
  }
}

/** Arrow-score voting. Upvotes are Mastodon favourites; downvotes use
 * the Yonder extension. The response entity carries the authoritative
 * `yonder.votes` block and replaces the optimistic-free local copy. */
async function vote(direction: 1 | -1) {
  if (busy.value) return;
  const st = props.status;
  const votes = st.yonder?.votes;
  if (!votes) return;
  busy.value = true;
  actionError.value = null;
  try {
    const updated =
      direction === 1
        ? votes.my_vote === 1
          ? await unfavourite(st.id)
          : await favourite(st.id)
        : votes.my_vote === -1
          ? await undownvote(st.id)
          : await downvote(st.id);
    if (updated.yonder?.votes)
      st.yonder = { ...st.yonder, votes: updated.yonder.votes };
    st.favourited = updated.favourited;
    st.favourites_count = updated.favourites_count;
  } catch (e) {
    actionError.value = e instanceof Error ? e.message : String(e);
  } finally {
    busy.value = false;
  }
}
</script>

<template>
  <div class="status-footer-wrap">
    <footer class="status-footer" :aria-label="t('status.actions')">
      <span
        v-if="status.yonder?.votes"
        class="status-footer__votes"
        data-testid="vote-control"
      >
        <button
          type="button"
          class="status-footer__btn"
          :class="{
            'status-footer__btn--active': status.yonder.votes.my_vote === 1,
          }"
          :aria-pressed="status.yonder.votes.my_vote === 1"
          :aria-label="t('status.upvote')"
          :disabled="!auth.isLoggedIn || busy"
          data-testid="upvote"
          @click="vote(1)"
        >
          <FontAwesomeIcon icon="arrow-up" />
        </button>
        <span class="status-footer__score" data-testid="vote-score">
          {{ status.yonder.votes.score }}
        </span>
        <button
          type="button"
          class="status-footer__btn"
          :class="{
            'status-footer__btn--active': status.yonder.votes.my_vote === -1,
          }"
          :aria-pressed="status.yonder.votes.my_vote === -1"
          :aria-label="t('status.downvote')"
          :disabled="!auth.isLoggedIn || busy"
          data-testid="downvote"
          @click="vote(-1)"
        >
          <FontAwesomeIcon icon="arrow-down" />
        </button>
      </span>
      <button
        type="button"
        class="status-footer__btn"
        :class="{ 'status-footer__btn--blocked': replyBlocked }"
        :aria-disabled="replyBlocked"
        :aria-label="t('status.reply')"
        :disabled="!auth.isLoggedIn"
        data-testid="reply"
        @click="replyClicked"
      >
        <FontAwesomeIcon icon="reply" />
        <span class="status-footer__count">{{ status.replies_count }}</span>
      </button>
      <button
        v-if="!status.yonder?.votes"
        type="button"
        class="status-footer__btn"
        :class="{ 'status-footer__btn--active': status.favourited }"
        :aria-pressed="status.favourited"
        :aria-label="t('status.like')"
        :disabled="!auth.isLoggedIn"
        data-testid="like"
        @click="
          toggle('favourited', 'favourites_count', favourite, unfavourite)
        "
      >
        <FontAwesomeIcon
          :icon="status.favourited ? 'heart' : ['far', 'heart']"
        />
        <span class="status-footer__count">{{ status.favourites_count }}</span>
      </button>
      <!-- A direct status has no public surface — boosting or quoting
         it would leak a private message, so the buttons don't render
         at all (not merely disabled). -->
      <button
        v-if="status.visibility !== 'direct'"
        type="button"
        class="status-footer__btn"
        :class="{ 'status-footer__btn--active': status.reblogged }"
        :aria-pressed="status.reblogged"
        :aria-label="t('status.boost')"
        :disabled="!auth.isLoggedIn"
        data-testid="boost"
        @click="toggle('reblogged', 'reblogs_count', reblog, unreblog)"
      >
        <FontAwesomeIcon icon="retweet" />
        <span class="status-footer__count">{{ status.reblogs_count }}</span>
      </button>
      <button
        v-if="status.visibility !== 'direct'"
        type="button"
        class="status-footer__btn"
        :class="{ 'status-footer__btn--blocked': quoteBlocked }"
        :aria-disabled="quoteBlocked"
        :aria-label="t('status.quote')"
        :disabled="!auth.isLoggedIn"
        data-testid="quote"
        @click="quoteClicked"
      >
        <FontAwesomeIcon icon="quote-left" />
        <span class="status-footer__count">{{ status.quotes_count }}</span>
      </button>
      <button
        type="button"
        class="status-footer__btn"
        :aria-label="t('status.react')"
        :disabled="!auth.isLoggedIn"
        data-testid="react"
        @click="emit('react', status)"
      >
        <FontAwesomeIcon :icon="['far', 'face-smile']" />
      </button>
      <button
        v-if="auth.isLoggedIn"
        type="button"
        class="status-footer__btn"
        :class="{ 'status-footer__btn--active': status.bookmarked }"
        :aria-pressed="status.bookmarked"
        :aria-label="t('status.bookmark')"
        data-testid="bookmark"
        @click="bookmarkClicked"
      >
        <FontAwesomeIcon
          :icon="status.bookmarked ? 'bookmark' : ['far', 'bookmark']"
        />
      </button>
    </footer>
    <SaveSheet v-if="saveOpen" :status="status" @close="saveOpen = false" />
    <p
      v-if="actionError"
      class="status-footer__error"
      role="alert"
      data-testid="status-action-error"
    >
      {{ actionError }}
    </p>
  </div>
</template>

<style scoped>
.status-footer {
  display: flex;
  gap: var(--space-5);
  padding-top: var(--space-2);
  margin-top: var(--space-2);
}
.status-footer__btn {
  display: inline-flex;
  align-items: center;
  gap: var(--space-2);
  border: 0;
  background: none;
  color: var(--text-faint);
  cursor: pointer;
  font: inherit;
  padding: var(--space-1);
  border-radius: var(--radius-sm);
}
.status-footer__btn:hover {
  color: var(--text);
  background: var(--bg-sunken);
}
.status-footer__btn--active {
  color: var(--accent-link);
}
/* A quote the viewer may not perform: grayed but still clickable —
   the click explains why instead of opening the composer. */
.status-footer__btn--blocked {
  color: var(--text-faint);
  opacity: 0.5;
  cursor: not-allowed;
}
.status-footer__btn--blocked:hover {
  color: var(--text-faint);
  background: none;
}
.status-footer__btn:disabled {
  opacity: 0.45;
  cursor: default;
}
.status-footer__count {
  font-size: var(--text-sm);
}

.status-footer__votes {
  display: inline-flex;
  align-items: center;
  gap: var(--space-1);
  margin-inline-end: var(--space-2);
}
.status-footer__score {
  min-width: 2ch;
  text-align: center;
  font-size: var(--text-sm);
  font-weight: 700;
}
.status-footer__error {
  margin: var(--space-1) 0 0;
  color: var(--danger);
  font-size: var(--text-sm);
}
</style>

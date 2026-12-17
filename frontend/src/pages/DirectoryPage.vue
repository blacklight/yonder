<script setup lang="ts">
import { computed, onMounted, ref, watch } from "vue";
import { useI18n } from "vue-i18n";
import { compactCount } from "@/utils/count";
import { listDirectory } from "@/api/directory";
import type { Account } from "@/api/entities";
import AccountRowSkeleton from "@/components/ui/AccountRowSkeleton.vue";
import Avatar from "@/components/ui/Avatar.vue";
import Button from "@/components/ui/Button.vue";
import EmojiText from "@/components/ui/EmojiText.vue";
import Tabs from "@/components/ui/Tabs.vue";
import { FontAwesomeIcon } from "@/icons";
import { useInstanceStore } from "@/stores/instance";

type DirectoryScope = "global" | "local";

const PAGE_SIZES = [10, 20, 40] as const;

const { t } = useI18n();
const instance = useInstanceStore();

const scope = ref<DirectoryScope>("global");
const pageSize = ref<number>(20);
const excludeBots = ref(true);
const page = ref(0);
const accounts = ref<Account[]>([]);
const loading = ref(true);
const error = ref<string | null>(null);
const hasMore = ref(false);

const tabs = computed(() => {
  const items: { key: DirectoryScope; label: string }[] = [];
  if (instance.profileDirectoryGlobalEnabled) {
    items.push({ key: "global", label: t("directory.tabs.global") });
  }
  if (instance.profileDirectoryLocalEnabled) {
    items.push({ key: "local", label: t("directory.tabs.local") });
  }
  return items;
});
const showPager = computed(() => page.value > 0 || hasMore.value);

let requestSeq = 0;

async function load() {
  const seq = ++requestSeq;
  loading.value = true;
  error.value = null;
  try {
    const result = await listDirectory({
      local: scope.value === "local",
      excludeBots: excludeBots.value,
      limit: pageSize.value,
      offset: page.value * pageSize.value,
    });
    if (seq !== requestSeq) return;
    hasMore.value = result.next !== undefined;
    accounts.value = result.items;
  } catch (e) {
    if (seq !== requestSeq) return;
    error.value = e instanceof Error ? e.message : t("common.error");
    accounts.value = [];
    hasMore.value = false;
  } finally {
    if (seq === requestSeq) loading.value = false;
  }
}

function reload() {
  page.value = 0;
  void load();
}

function setScope(next: DirectoryScope) {
  if (scope.value !== next) {
    scope.value = next;
    reload();
  }
}

function prevPage() {
  if (page.value > 0) {
    page.value -= 1;
    void load();
  }
}

function nextPage() {
  if (hasMore.value) {
    page.value += 1;
    void load();
  }
}

watch([pageSize, excludeBots], reload);

onMounted(async () => {
  await instance.ensure();
  if (
    !instance.profileDirectoryGlobalEnabled &&
    instance.profileDirectoryLocalEnabled
  ) {
    scope.value = "local";
  }
  await load();
});
</script>

<template>
  <section class="directory-page">
    <header class="directory-page__header">
      <h1>{{ t("directory.title") }}</h1>
      <p>{{ t("directory.intro") }}</p>
    </header>

    <Tabs
      v-if="tabs.length > 1"
      :model-value="scope"
      :items="tabs"
      :label="t('directory.tabs.label')"
      @update:model-value="setScope"
    />

    <div class="directory-page__controls">
      <label class="directory-page__control directory-page__control--check">
        <input
          v-model="excludeBots"
          type="checkbox"
          data-testid="exclude-bots"
        />
        <span>{{ t("directory.excludeBots") }}</span>
      </label>
      <label class="directory-page__control">
        <span>{{ t("directory.perPage") }}</span>
        <select v-model.number="pageSize" data-testid="per-page">
          <option v-for="n in PAGE_SIZES" :key="n" :value="n">{{ n }}</option>
        </select>
      </label>
    </div>

    <ul
      v-if="loading && !accounts.length"
      class="directory-page__list"
      role="status"
      :aria-label="t('common.loading')"
    >
      <li v-for="n in 6" :key="n"><AccountRowSkeleton size="md" /></li>
    </ul>
    <div v-else-if="error" class="directory-page__state directory-page__error">
      <p>{{ error }}</p>
      <Button size="sm" @click="load">{{ t("timeline.retry") }}</Button>
    </div>
    <p v-else-if="!accounts.length" class="directory-page__state">
      {{ t("directory.empty") }}
    </p>
    <template v-else>
      <ul class="directory-page__list" :aria-busy="loading || undefined">
        <li v-for="account in accounts" :key="account.id">
          <router-link
            :to="`/@${account.acct}`"
            class="directory-page__row"
            data-testid="profile-card"
          >
            <Avatar
              :src="account.avatar"
              :name="account.display_name || account.acct"
              size="md"
            />
            <span class="directory-page__names">
              <span class="directory-page__display">
                <EmojiText
                  :text="account.display_name || account.username"
                  :emojis="account.emojis"
                />
              </span>
              <span class="directory-page__acct">@{{ account.acct }}</span>
            </span>
            <span class="directory-page__followers">
              {{
                t("directory.followers", {
                  count: compactCount(account.followers_count ?? 0),
                })
              }}
            </span>
          </router-link>
        </li>
        <li v-for="n in loading ? 2 : 0" :key="`skel-${n}`">
          <AccountRowSkeleton size="md" />
        </li>
      </ul>

      <nav
        v-if="showPager"
        class="directory-page__pager"
        :aria-label="t('directory.pagination')"
      >
        <Button
          size="sm"
          variant="secondary"
          :disabled="page === 0 || loading"
          data-testid="prev-page"
          @click="prevPage"
        >
          <FontAwesomeIcon icon="chevron-left" />
          {{ t("directory.prev") }}
        </Button>
        <span class="directory-page__page">{{
          t("directory.page", { n: page + 1 })
        }}</span>
        <Button
          size="sm"
          variant="secondary"
          :disabled="!hasMore || loading"
          data-testid="next-page"
          @click="nextPage"
        >
          {{ t("directory.next") }}
          <FontAwesomeIcon icon="chevron-right" />
        </Button>
      </nav>
    </template>
  </section>
</template>

<style scoped>
.directory-page__header {
  margin-bottom: var(--space-4);
}
.directory-page__header p {
  color: var(--text-muted);
}
.directory-page__controls {
  display: flex;
  justify-content: flex-end;
  margin-bottom: var(--space-3);
}
.directory-page__control {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  color: var(--text-muted);
  font-size: var(--text-sm);
}
.directory-page__control select {
  color: var(--text);
  background: var(--bg-raised);
  border: 1px solid var(--border);
  border-radius: var(--radius-md);
  padding: var(--space-1) var(--space-2);
}
.directory-page__list {
  list-style: none;
  margin: 0;
  padding: 0;
  border: 1px solid var(--border);
  border-radius: var(--radius-md);
  overflow: hidden;
}
.directory-page__list li + li {
  border-top: 1px solid var(--border);
}
.directory-page__row {
  display: flex;
  align-items: center;
  gap: var(--space-3);
  padding: var(--space-3);
  color: var(--text);
  text-decoration: none;
}
.directory-page__row:hover {
  background: var(--bg-hover, var(--bg-sunken));
}
.directory-page__names {
  display: flex;
  flex: 1;
  min-width: 0;
  flex-direction: column;
}
.directory-page__display {
  font-weight: 600;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.directory-page__acct {
  color: var(--text-muted);
  font-size: var(--text-sm);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.directory-page__followers {
  flex-shrink: 0;
  color: var(--text-muted);
  font-size: var(--text-sm);
  font-variant-numeric: tabular-nums;
}
.directory-page__state {
  padding: var(--space-4) 0;
  color: var(--text-muted);
}
.directory-page__error p {
  color: var(--danger);
  margin-bottom: var(--space-2);
}
.directory-page__pager {
  display: flex;
  align-items: center;
  gap: var(--space-3);
  margin-top: var(--space-4);
}
.directory-page__page {
  font-size: var(--text-sm);
  color: var(--text-muted);
}
</style>

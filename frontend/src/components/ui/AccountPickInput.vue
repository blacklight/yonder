<script setup lang="ts">
import { computed, useId, watch } from "vue";
import type { Account } from "@/api/entities";
import Avatar from "@/components/ui/Avatar.vue";
import EmojiText from "@/components/ui/EmojiText.vue";
import Input from "@/components/ui/Input.vue";
import { useSearchStore } from "@/stores/search";

/**
 * Account autocomplete input — the search bar's debounced prefix
 * suggestions with pick semantics instead of navigation. Never
 * resolves remotely per keystroke (the store contract); picking a
 * suggestion writes `@acct` into the input and exposes the account
 * through `v-model:picked`. Typing anything that no longer matches
 * the picked handle exactly clears the pick, so parents can tell a
 * selection apart from free text.
 */
const props = defineProps<{
  modelValue: string;
  picked: Account | null;
  label: string;
  placeholder?: string;
  /** Account ids hidden from the suggestions (current members…). */
  excludeIds?: ReadonlySet<string>;
}>();
const emit = defineEmits<{
  "update:modelValue": [value: string];
  "update:picked": [account: Account | null];
}>();

const searchStore = useSearchStore();
// `useId` namespaces the store owner key — two pickers on one page
// (moderator add + ownership transfer) must not share suggestions.
const ownerKey = `account-pick-${useId()}`;

const suggestions = computed(() => {
  if (searchStore.suggestionOwner !== ownerKey) return [];
  return (searchStore.suggestions?.accounts ?? []).filter(
    (a) => !a.group && !props.excludeIds?.has(a.id),
  );
});

watch(
  () => props.modelValue,
  (value) => {
    const handle = value.trim().replace(/^@+/, "");
    if (props.picked && handle === props.picked.acct) {
      searchStore.clearSuggestions();
      return;
    }
    if (props.picked) emit("update:picked", null);
    searchStore.suggest(value, 300, ownerKey);
  },
);

function pick(account: Account) {
  emit("update:picked", account);
  emit("update:modelValue", `@${account.acct}`);
  searchStore.clearSuggestions();
}

function onInput(value: string) {
  emit("update:modelValue", value);
}

function clearSuggestions() {
  searchStore.clearSuggestions();
}

defineExpose({ clearSuggestions });
</script>

<template>
  <div class="account-pick" @keydown.escape="clearSuggestions">
    <Input
      :model-value="modelValue"
      :label="label"
      :placeholder="placeholder"
      @update:model-value="onInput"
    />
    <ul
      v-if="suggestions.length"
      class="account-pick__suggestions"
      role="listbox"
    >
      <li
        v-for="account in suggestions"
        :key="account.id"
        class="account-pick__suggestion"
        role="option"
        aria-selected="false"
        tabindex="0"
        @click="pick(account)"
        @keydown.enter="pick(account)"
      >
        <Avatar
          :src="account.avatar"
          :name="account.display_name || account.acct"
          size="sm"
        />
        <span class="account-pick__names">
          <span class="account-pick__display"
            ><EmojiText
              :text="account.display_name || account.username"
              :emojis="account.emojis"
          /></span>
          <span class="account-pick__acct">@{{ account.acct }}</span>
        </span>
      </li>
    </ul>
  </div>
</template>

<style scoped>
.account-pick {
  position: relative;
  flex: 1;
  min-width: 0;
}
.account-pick__suggestions {
  position: absolute;
  top: 100%;
  left: 0;
  right: 0;
  z-index: 20;
  margin: var(--space-1) 0 0;
  padding: var(--space-2) 0;
  list-style: none;
  background: var(--bg-raised);
  border: 1px solid var(--border);
  border-radius: var(--radius-md);
  box-shadow: 0 4px 12px rgb(0 0 0 / 0.12);
  max-height: 20rem;
  overflow-y: auto;
}
.account-pick__suggestion {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  padding: var(--space-2) var(--space-3);
  cursor: pointer;
}
.account-pick__suggestion:hover {
  background: var(--bg-hover, var(--bg-sunken));
}
.account-pick__suggestion:focus {
  background: var(--accent-soft);
}
.account-pick__names {
  display: flex;
  flex-direction: column;
  min-width: 0;
}
.account-pick__display {
  font-weight: 600;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.account-pick__acct {
  color: var(--text-muted);
  font-size: var(--text-sm);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
</style>

<script setup lang="ts">
import { onMounted, reactive, ref } from "vue";
import { useI18n } from "vue-i18n";
import { ApiError } from "@/api/errors";
import {
  addFilterKeyword,
  createFilter,
  deleteFilter,
  deleteFilterKeyword,
  listFilters,
  updateFilter,
  updateFilterKeyword,
} from "@/api/settings";
import type { Filter, FilterKeyword } from "@/api/entities";
import { formatRelativeDate } from "@/utils/relativeDate";
import Button from "@/components/ui/Button.vue";
import Card from "@/components/ui/Card.vue";
import Skeleton from "@/components/ui/Skeleton.vue";
import SettingsNav from "@/components/settings/SettingsNav.vue";

const { t } = useI18n();

const CONTEXTS = [
  "home",
  "notifications",
  "public",
  "thread",
  "account",
] as const;
const ACTIONS = ["warn", "blur", "hide"] as const;
// Seconds; "" = never. `0` never leaves the create form — the backend
// rejects it there (`create_expiry_from_seconds`); on update "" maps to
// 0, the backend's clear value.
const EXPIRY_DAYS = [1, 7, 30] as const;

// ---------------------------------------------------------------------------
// List
// ---------------------------------------------------------------------------

const filters = ref<Filter[]>([]);
const loading = ref(true);
const listError = ref("");

async function refresh() {
  listError.value = "";
  try {
    filters.value = await listFilters();
    ensureDrafts();
  } catch (e) {
    listError.value = e instanceof ApiError ? e.message : String(e);
  } finally {
    loading.value = false;
  }
}

function isExpired(filter: Filter) {
  return filter.expires_at
    ? new Date(filter.expires_at).getTime() <= Date.now()
    : false;
}

// ---------------------------------------------------------------------------
// Create
// ---------------------------------------------------------------------------

const form = reactive({
  title: "",
  contexts: [] as string[],
  action: "warn",
  expiry: "" as "" | number,
});
const creating = ref(false);
const createError = ref("");

function resetForm() {
  form.title = "";
  form.contexts = [];
  form.action = "warn";
  form.expiry = "";
}

async function submit() {
  createError.value = "";
  if (!form.title.trim()) {
    createError.value = t("settingsFilters.form.errorTitle");
    return;
  }
  if (!form.contexts.length) {
    createError.value = t("settingsFilters.form.errorContext");
    return;
  }
  creating.value = true;
  try {
    const body: {
      title: string;
      context: string[];
      filter_action: string;
      expires_in?: number;
    } = {
      title: form.title.trim(),
      context: [...form.contexts],
      filter_action: form.action,
    };
    if (form.expiry) body.expires_in = Number(form.expiry);
    const created = await createFilter(body);
    filters.value = [created, ...filters.value];
    ensureDrafts();
    resetForm();
  } catch (e) {
    createError.value = e instanceof ApiError ? e.message : String(e);
  } finally {
    creating.value = false;
  }
}

// ---------------------------------------------------------------------------
// Edit / delete
// ---------------------------------------------------------------------------

// Two-click delete, as on the invites page: the first click arms the
// row, the second (danger) click calls the API.
const confirming = ref<string | null>(null);
const deleting = ref(false);

// `expiry: "keep"` only appears for filters that have an expiry — the
// default on edit so saving other fields never clears it by accident.
const editingId = ref<string | null>(null);
const editForm = reactive({
  title: "",
  contexts: [] as string[],
  action: "warn",
  expiry: "" as "" | number | "keep",
});
const saving = ref(false);
const rowError = ref<Record<string, string>>({});

function rowErr(id: string, e: unknown) {
  rowError.value = {
    ...rowError.value,
    [id]: e instanceof ApiError ? e.message : String(e),
  };
}

function startEdit(filter: Filter) {
  editingId.value = filter.id;
  editForm.title = filter.title;
  editForm.contexts = [...filter.context];
  editForm.action = filter.filter_action;
  editForm.expiry = filter.expires_at ? "keep" : "";
}

function cancelEdit() {
  editingId.value = null;
}

async function saveEdit(filter: Filter) {
  rowError.value = { ...rowError.value, [filter.id]: "" };
  if (!editForm.title.trim() || !editForm.contexts.length) {
    rowError.value = {
      ...rowError.value,
      [filter.id]: t(
        editForm.title.trim()
          ? "settingsFilters.form.errorContext"
          : "settingsFilters.form.errorTitle",
      ),
    };
    return;
  }
  saving.value = true;
  try {
    const body: {
      title?: string;
      context?: string[];
      filter_action?: string;
      expires_in?: number;
    } = {};
    if (editForm.title.trim() !== filter.title)
      body.title = editForm.title.trim();
    if (
      editForm.contexts.length !== filter.context.length ||
      editForm.contexts.some((c) => !filter.context.includes(c))
    )
      body.context = [...editForm.contexts];
    if (editForm.action !== filter.filter_action)
      body.filter_action = editForm.action;
    if (editForm.expiry !== "keep") {
      // "" clears the expiry (backend: `expires_in: 0` on update).
      body.expires_in = editForm.expiry === "" ? 0 : Number(editForm.expiry);
    }
    const updated = Object.keys(body).length
      ? await updateFilter(filter.id, body)
      : filter;
    filters.value = filters.value.map((f) =>
      f.id === filter.id ? updated : f,
    );
    editingId.value = null;
  } catch (e) {
    rowErr(filter.id, e);
  } finally {
    saving.value = false;
  }
}

async function remove(filter: Filter) {
  deleting.value = true;
  rowError.value = { ...rowError.value, [filter.id]: "" };
  try {
    await deleteFilter(filter.id);
    filters.value = filters.value.filter((f) => f.id !== filter.id);
  } catch (e) {
    rowErr(filter.id, e);
  } finally {
    deleting.value = false;
    confirming.value = null;
  }
}

// ---------------------------------------------------------------------------
// Keywords
// ---------------------------------------------------------------------------

const drafts = reactive<Record<string, { text: string; wholeWord: boolean }>>(
  {},
);
const addingKeyword = ref<Record<string, boolean>>({});

// One draft (and busy flag) per filter, created when the list loads or
// changes — never during render.
function ensureDrafts() {
  for (const f of filters.value)
    if (!drafts[f.id]) drafts[f.id] = { text: "", wholeWord: true };
}

async function addKeyword(filter: Filter) {
  const d = drafts[filter.id];
  rowError.value = { ...rowError.value, [filter.id]: "" };
  if (!d || !d.text.trim()) return;
  addingKeyword.value = { ...addingKeyword.value, [filter.id]: true };
  try {
    const kw = await addFilterKeyword(filter.id, d.text.trim(), d.wholeWord);
    filters.value = filters.value.map((f) =>
      f.id === filter.id ? { ...f, keywords: [...f.keywords, kw] } : f,
    );
    d.text = "";
    d.wholeWord = true;
  } catch (e) {
    rowErr(filter.id, e);
  } finally {
    addingKeyword.value = { ...addingKeyword.value, [filter.id]: false };
  }
}

async function removeKeyword(filter: Filter, kw: FilterKeyword) {
  rowError.value = { ...rowError.value, [filter.id]: "" };
  try {
    await deleteFilterKeyword(kw.id);
    filters.value = filters.value.map((f) =>
      f.id === filter.id
        ? { ...f, keywords: f.keywords.filter((k) => k.id !== kw.id) }
        : f,
    );
  } catch (e) {
    rowErr(filter.id, e);
  }
}

async function toggleWholeWord(filter: Filter, kw: FilterKeyword) {
  rowError.value = { ...rowError.value, [filter.id]: "" };
  try {
    const updated = await updateFilterKeyword(kw.id, !kw.whole_word);
    filters.value = filters.value.map((f) =>
      f.id === filter.id
        ? {
            ...f,
            keywords: f.keywords.map((k) => (k.id === kw.id ? updated : k)),
          }
        : f,
    );
  } catch (e) {
    rowErr(filter.id, e);
  }
}

onMounted(() => {
  void refresh();
});
</script>

<template>
  <div>
    <SettingsNav />
    <Card>
      <template #header>{{ t("settingsFilters.title") }}</template>
      <div class="filters">
        <p class="filters__hint">{{ t("settingsFilters.hint") }}</p>

        <section class="filters__group">
          <h3 class="filters__group-title">
            {{ t("settingsFilters.groupCreate") }}
          </h3>
          <form class="filters__form" @submit.prevent="submit">
            <label class="filters__field">
              <span>{{ t("settingsFilters.form.title") }}</span>
              <input
                v-model="form.title"
                type="text"
                required
                :placeholder="t('settingsFilters.form.titlePlaceholder')"
              />
            </label>
            <fieldset class="filters__field">
              <legend>{{ t("settingsFilters.form.context") }}</legend>
              <label v-for="c in CONTEXTS" :key="c" class="filters__check">
                <input v-model="form.contexts" type="checkbox" :value="c" />
                <span>{{ t(`settingsFilters.contexts.${c}`) }}</span>
              </label>
            </fieldset>
            <label class="filters__field">
              <span>{{ t("settingsFilters.form.action") }}</span>
              <select v-model="form.action">
                <option v-for="a in ACTIONS" :key="a" :value="a">
                  {{ t(`settingsFilters.actions.${a}`) }}
                </option>
              </select>
            </label>
            <label class="filters__field">
              <span>{{ t("settingsFilters.form.expires") }}</span>
              <select v-model="form.expiry">
                <option value="">
                  {{ t("settingsFilters.expires.never") }}
                </option>
                <option v-for="d in EXPIRY_DAYS" :key="d" :value="d * 86400">
                  {{ t("settingsFilters.expires.days", d) }}
                </option>
              </select>
            </label>
            <p v-if="createError" class="filters__error" role="alert">
              {{ createError }}
            </p>
            <div>
              <Button type="submit" :loading="creating" :disabled="creating">
                {{ t("settingsFilters.create") }}
              </Button>
            </div>
          </form>
        </section>

        <section class="filters__group">
          <h3 class="filters__group-title">
            {{ t("settingsFilters.groupList") }}
          </h3>
          <p v-if="listError" class="filters__error" role="alert">
            {{ listError }}
          </p>
          <ul
            v-if="loading"
            class="filters__list"
            role="status"
            :aria-label="t('common.loading')"
          >
            <li v-for="n in 2" :key="n" class="filters__row">
              <div class="filters__skel">
                <Skeleton width="45%" />
                <Skeleton width="60%" height="0.75em" />
              </div>
            </li>
          </ul>
          <ul v-else-if="filters.length" class="filters__list">
            <li v-for="f in filters" :key="f.id" class="filters__row">
              <template v-if="editingId === f.id">
                <form
                  class="filters__form filters__edit"
                  @submit.prevent="saveEdit(f)"
                >
                  <label class="filters__field">
                    <span>{{ t("settingsFilters.form.title") }}</span>
                    <input v-model="editForm.title" type="text" required />
                  </label>
                  <fieldset class="filters__field">
                    <legend>{{ t("settingsFilters.form.context") }}</legend>
                    <label
                      v-for="c in CONTEXTS"
                      :key="c"
                      class="filters__check"
                    >
                      <input
                        v-model="editForm.contexts"
                        type="checkbox"
                        :value="c"
                      />
                      <span>{{ t(`settingsFilters.contexts.${c}`) }}</span>
                    </label>
                  </fieldset>
                  <label class="filters__field">
                    <span>{{ t("settingsFilters.form.action") }}</span>
                    <select v-model="editForm.action">
                      <option v-for="a in ACTIONS" :key="a" :value="a">
                        {{ t(`settingsFilters.actions.${a}`) }}
                      </option>
                    </select>
                  </label>
                  <label class="filters__field">
                    <span>{{ t("settingsFilters.form.expires") }}</span>
                    <select v-model="editForm.expiry">
                      <option v-if="f.expires_at" value="keep">
                        {{
                          t("settingsFilters.expires.keep", {
                            when: formatRelativeDate(f.expires_at),
                          })
                        }}
                      </option>
                      <option value="">
                        {{ t("settingsFilters.expires.never") }}
                      </option>
                      <option
                        v-for="d in EXPIRY_DAYS"
                        :key="d"
                        :value="d * 86400"
                      >
                        {{ t("settingsFilters.expires.days", d) }}
                      </option>
                    </select>
                  </label>
                  <p v-if="rowError[f.id]" class="filters__error" role="alert">
                    {{ rowError[f.id] }}
                  </p>
                  <div class="filters__actions">
                    <Button type="submit" :loading="saving" :disabled="saving">
                      {{ t("settingsFilters.save") }}
                    </Button>
                    <Button variant="secondary" size="sm" @click="cancelEdit">
                      {{ t("settingsFilters.cancel") }}
                    </Button>
                  </div>
                </form>
              </template>
              <template v-else>
                <div class="filters__main">
                  <span class="filters__name">
                    {{ f.title }}
                    <span class="filters__badge">{{
                      t(`settingsFilters.actions.${f.filter_action}`)
                    }}</span>
                    <span v-if="isExpired(f)" class="filters__badge">{{
                      t("settingsFilters.expired")
                    }}</span>
                  </span>
                  <div class="filters__chips">
                    <span
                      v-for="c in f.context"
                      :key="c"
                      class="filters__chip"
                      >{{ t(`settingsFilters.contexts.${c}`) }}</span
                    >
                    <span v-if="f.expires_at" class="filters__chip">
                      <template v-if="!isExpired(f)">{{
                        t("settingsFilters.expiresOn", {
                          when: formatRelativeDate(f.expires_at),
                        })
                      }}</template>
                      <template v-else>{{
                        t("settingsFilters.expiredOn", {
                          when: formatRelativeDate(f.expires_at),
                        })
                      }}</template>
                    </span>
                    <span v-else class="filters__chip">{{
                      t("settingsFilters.neverExpires")
                    }}</span>
                  </div>
                  <div v-if="f.keywords.length" class="filters__keywords">
                    <span
                      v-for="kw in f.keywords"
                      :key="kw.id"
                      class="filters__kw"
                      :class="{ 'filters__kw--whole': kw.whole_word }"
                    >
                      <button
                        type="button"
                        class="filters__kw-toggle"
                        :title="t('settingsFilters.keywords.wholeWord')"
                        @click="toggleWholeWord(f, kw)"
                      >
                        {{ kw.keyword }}
                      </button>
                      <button
                        type="button"
                        class="filters__kw-remove"
                        :aria-label="t('settingsFilters.keywords.remove')"
                        @click="removeKeyword(f, kw)"
                      >
                        ×
                      </button>
                    </span>
                  </div>
                  <p v-else class="filters__hint">
                    {{ t("settingsFilters.keywords.empty") }}
                  </p>
                  <form
                    class="filters__kw-form"
                    @submit.prevent="addKeyword(f)"
                  >
                    <input
                      v-model="drafts[f.id].text"
                      type="text"
                      required
                      :placeholder="t('settingsFilters.keywords.placeholder')"
                    />
                    <label class="filters__check">
                      <input v-model="drafts[f.id].wholeWord" type="checkbox" />
                      <span>{{ t("settingsFilters.keywords.wholeWord") }}</span>
                    </label>
                    <Button
                      type="submit"
                      variant="secondary"
                      size="sm"
                      :loading="addingKeyword[f.id]"
                      :disabled="addingKeyword[f.id]"
                    >
                      {{ t("settingsFilters.keywords.add") }}
                    </Button>
                  </form>
                  <p v-if="rowError[f.id]" class="filters__error" role="alert">
                    {{ rowError[f.id] }}
                  </p>
                </div>
                <div class="filters__actions">
                  <Button variant="secondary" size="sm" @click="startEdit(f)">
                    {{ t("settingsFilters.edit") }}
                  </Button>
                  <template v-if="confirming === f.id">
                    <Button
                      variant="danger"
                      size="sm"
                      :loading="deleting"
                      @click="remove(f)"
                      >{{ t("settingsFilters.confirmDelete") }}</Button
                    >
                    <Button
                      variant="secondary"
                      size="sm"
                      @click="confirming = null"
                      >{{ t("settingsFilters.cancel") }}</Button
                    >
                  </template>
                  <Button
                    v-else
                    variant="secondary"
                    size="sm"
                    @click="confirming = f.id"
                    >{{ t("settingsFilters.delete") }}</Button
                  >
                </div>
              </template>
            </li>
          </ul>
          <p v-else-if="!loading" class="filters__hint">
            {{ t("settingsFilters.empty") }}
          </p>
        </section>
      </div>
    </Card>
  </div>
</template>

<style scoped>
.filters {
  display: flex;
  flex-direction: column;
  gap: var(--space-6);
}
.filters__group {
  display: flex;
  flex-direction: column;
  gap: var(--space-2);
}
.filters__group-title {
  margin: 0;
  padding-bottom: var(--space-2);
  border-bottom: 1px solid var(--border);
  font-size: var(--text-sm);
  font-weight: 600;
  text-transform: uppercase;
  letter-spacing: 0.05em;
  color: var(--text-muted);
}
.filters__form {
  display: flex;
  flex-direction: column;
  gap: var(--space-3);
  max-width: 26rem;
}
.filters__edit {
  max-width: none;
}
.filters__field {
  display: flex;
  flex-direction: column;
  gap: var(--space-1);
  font-size: var(--text-sm);
  border: 0;
  margin: 0;
  padding: 0;
}
.filters__check {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  font-size: var(--text-sm);
  cursor: pointer;
}
.filters__hint {
  margin: 0;
  font-size: var(--text-sm);
  color: var(--text-muted);
}
.filters__error {
  margin: 0;
  color: var(--danger);
}
.filters__list {
  display: flex;
  flex-direction: column;
  margin: 0;
  padding: 0;
  list-style: none;
}
.filters__row {
  display: flex;
  align-items: flex-start;
  justify-content: space-between;
  gap: var(--space-3);
  padding: var(--space-3) 0;
  border-top: 1px solid var(--border);
  flex-wrap: wrap;
}
.filters__skel {
  display: flex;
  flex-direction: column;
  gap: var(--space-2);
  padding: var(--space-1) 0;
  width: 100%;
}
.filters__main {
  display: flex;
  flex-direction: column;
  gap: var(--space-2);
  min-width: 0;
  flex: 1;
}
.filters__name {
  font-weight: 600;
  display: flex;
  align-items: center;
  gap: var(--space-2);
  flex-wrap: wrap;
}
.filters__badge {
  padding: 0 var(--space-2);
  border-radius: var(--radius-full);
  background: var(--accent-soft);
  color: var(--accent);
  font-size: var(--text-xs);
  font-weight: 700;
  text-transform: uppercase;
}
.filters__chips {
  display: flex;
  gap: var(--space-1);
  flex-wrap: wrap;
}
.filters__chip {
  padding: 0 var(--space-2);
  border-radius: var(--radius-full);
  border: 1px solid var(--border);
  font-size: var(--text-xs);
  color: var(--text-muted);
}
.filters__keywords {
  display: flex;
  gap: var(--space-1);
  flex-wrap: wrap;
}
.filters__kw {
  display: inline-flex;
  align-items: stretch;
  border: 1px solid var(--border);
  border-radius: var(--radius-full);
  overflow: hidden;
  font-size: var(--text-xs);
}
.filters__kw--whole {
  border-color: var(--accent);
}
.filters__kw-toggle {
  border: 0;
  background: transparent;
  padding: var(--space-1) var(--space-2);
  cursor: pointer;
  font: inherit;
}
.filters__kw-remove {
  border: 0;
  background: transparent;
  padding: var(--space-1) var(--space-2);
  cursor: pointer;
  color: var(--text-muted);
}
.filters__kw-form {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  flex-wrap: wrap;
}
.filters__kw-form input[type="text"] {
  flex: 1;
  min-width: 10rem;
  max-width: 20rem;
}
.filters__actions {
  display: flex;
  gap: var(--space-2);
}
input[type="text"],
select {
  background: var(--bg-raised);
  border: 1px solid var(--border);
  border-radius: var(--radius-md);
  padding: var(--space-2) var(--space-3);
}
@media (max-width: 768px) {
  .filters__row {
    align-items: flex-start;
    flex-direction: column;
  }
}
</style>

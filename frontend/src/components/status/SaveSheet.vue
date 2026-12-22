<script setup lang="ts">
import { onMounted, ref } from "vue";
import { useI18n } from "vue-i18n";
import {
  addCollectionStatus,
  createCollection,
  listCollections,
  removeCollectionStatus,
  statusCollections,
} from "@/api/collections";
import { bookmark, unbookmark } from "@/api/statuses";
import { ApiError } from "@/api/errors";
import type { Status } from "@/api/entities";
import type { Collection, CollectionVisibility } from "@/api/entities";
import Button from "@/components/ui/Button.vue";
import Input from "@/components/ui/Input.vue";
import Modal from "@/components/ui/Modal.vue";
import Spinner from "@/components/ui/Spinner.vue";
import { FontAwesomeIcon } from "@/icons";

const props = defineProps<{ status: Status }>();
const emit = defineEmits<{
  close: [];
  /** The status after a bookmark write-through, mirroring the footer's
   * optimistic-toggle state update. */
  updated: [status: Status];
}>();
const { t } = useI18n();

const loading = ref(true);
const loadError = ref<string | null>(null);
const rowError = ref<string | null>(null);
const collections = ref<Collection[]>([]);
const contained = ref<Set<string>>(new Set());
const busy = ref<Set<string>>(new Set());
const newOpen = ref(false);
const newTitle = ref("");
const newVisibility = ref<CollectionVisibility>("private");
const creating = ref(false);

const VISIBILITIES: CollectionVisibility[] = [
  "private",
  "local",
  "followers_only",
  "public",
];

function message(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

function setBusy(key: string, on: boolean) {
  const next = new Set(busy.value);
  if (on) next.add(key);
  else next.delete(key);
  busy.value = next;
}

function setContained(id: string, on: boolean) {
  const next = new Set(contained.value);
  if (on) next.add(id);
  else next.delete(id);
  contained.value = next;
}

async function load() {
  loading.value = true;
  loadError.value = null;
  try {
    const [mine, containing] = await Promise.all([
      listCollections(),
      statusCollections(props.status.id),
    ]);
    collections.value = mine;
    contained.value = new Set(containing.map((c) => c.id));
  } catch (e) {
    loadError.value = message(e);
  } finally {
    loading.value = false;
  }
}

async function toggleBookmark() {
  if (busy.value.has("bookmarks")) return;
  setBusy("bookmarks", true);
  rowError.value = null;
  const st = props.status;
  const was = st.bookmarked;
  st.bookmarked = !was;
  try {
    await (was ? unbookmark : bookmark)(st.id);
    emit("updated", st);
  } catch (e) {
    st.bookmarked = was;
    rowError.value = message(e);
  } finally {
    setBusy("bookmarks", false);
  }
}

async function toggleCollection(collection: Collection) {
  if (busy.value.has(collection.id)) return;
  setBusy(collection.id, true);
  rowError.value = null;
  const was = contained.value.has(collection.id);
  setContained(collection.id, !was);
  try {
    if (was) await removeCollectionStatus(collection.id, props.status.id);
    else await addCollectionStatus(collection.id, props.status.id);
  } catch (e) {
    setContained(collection.id, was);
    // The API's 403/422 bodies carry the consent/visibility explanation;
    // surface that exact message rather than replacing it with a generic one.
    rowError.value = e instanceof ApiError ? e.message : message(e);
  } finally {
    setBusy(collection.id, false);
  }
}

async function createAndAdd() {
  const title = newTitle.value.trim();
  if (!title || creating.value) return;
  creating.value = true;
  rowError.value = null;
  try {
    const collection = await createCollection({
      title,
      visibility: newVisibility.value,
    });
    // The collection exists even when this first add is refused (for
    // example by the author's canCollect policy). Keep it in the sheet
    // so the user can retry or remove the item themselves instead of
    // creating duplicates.
    collections.value = [...collections.value, collection];
    try {
      await addCollectionStatus(collection.id, props.status.id);
      setContained(collection.id, true);
      newTitle.value = "";
      newVisibility.value = "private";
      newOpen.value = false;
    } catch (e) {
      rowError.value = e instanceof ApiError ? e.message : message(e);
    }
  } catch (e) {
    rowError.value = e instanceof ApiError ? e.message : message(e);
  } finally {
    creating.value = false;
  }
}

onMounted(load);
</script>

<template>
  <Modal :title="t('collections.saveTitle')" @close="emit('close')">
    <div class="save-sheet">
      <div v-if="loading" class="save-sheet__loading" role="status">
        <Spinner />
      </div>
      <p v-else-if="loadError" class="save-sheet__error" role="alert">
        {{ loadError }}
      </p>
      <template v-else>
        <ul class="save-sheet__rows">
          <li>
            <label class="save-sheet__row" data-testid="save-bookmarks-row">
              <input
                type="checkbox"
                :checked="status.bookmarked"
                :disabled="busy.has('bookmarks')"
                @change="toggleBookmark"
              />
              <FontAwesomeIcon icon="bookmark" />
              <span class="save-sheet__label">{{ t("nav.bookmarks") }}</span>
            </label>
          </li>
          <li v-for="collection in collections" :key="collection.id">
            <label
              class="save-sheet__row"
              :data-testid="`save-collection-${collection.id}`"
            >
              <input
                type="checkbox"
                :checked="contained.has(collection.id)"
                :disabled="busy.has(collection.id)"
                @change="toggleCollection(collection)"
              />
              <FontAwesomeIcon icon="folder-open" />
              <span class="save-sheet__label">{{ collection.title }}</span>
              <span class="save-sheet__visibility">
                {{ t(`collections.visibility.${collection.visibility}`) }}
              </span>
            </label>
          </li>
        </ul>
        <p v-if="!collections.length" class="save-sheet__empty">
          {{ t("collections.emptyMine") }}
        </p>
        <p v-if="rowError" class="save-sheet__error" role="alert">
          {{ rowError }}
        </p>
        <form
          v-if="newOpen"
          class="save-sheet__new"
          data-testid="save-new-collection"
          @submit.prevent="createAndAdd"
        >
          <Input
            v-model="newTitle"
            :label="t('collections.titleLabel')"
            :maxlength="500"
            required
          />
          <label class="save-sheet__field">
            <span>{{ t("collections.visibilityLabel") }}</span>
            <select v-model="newVisibility" class="save-sheet__select">
              <option v-for="v in VISIBILITIES" :key="v" :value="v">
                {{ t(`collections.visibility.${v}`) }}
              </option>
            </select>
          </label>
          <div class="save-sheet__actions">
            <Button
              type="submit"
              size="sm"
              :loading="creating"
              :disabled="!newTitle.trim()"
            >
              {{ t("collections.createAndAdd") }}
            </Button>
          </div>
        </form>
        <Button
          v-else
          variant="secondary"
          size="sm"
          data-testid="save-new-open"
          @click="newOpen = true"
        >
          <FontAwesomeIcon icon="plus" />
          {{ t("collections.addToNew") }}
        </Button>
      </template>
    </div>
  </Modal>
</template>

<style scoped>
.save-sheet {
  display: flex;
  flex-direction: column;
  gap: var(--space-3);
}
.save-sheet__loading {
  display: grid;
  place-items: center;
  padding: var(--space-5);
}
.save-sheet__rows {
  list-style: none;
  margin: 0;
  padding: 0;
  display: flex;
  flex-direction: column;
}
.save-sheet__row {
  display: flex;
  align-items: center;
  gap: var(--space-3);
  padding: var(--space-2) 0;
  cursor: pointer;
}
.save-sheet__row input {
  flex-shrink: 0;
}
.save-sheet__label {
  flex: 1;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.save-sheet__visibility {
  color: var(--text-faint);
  font-size: var(--text-sm);
}
.save-sheet__empty {
  margin: 0;
  color: var(--text-muted);
  font-size: var(--text-sm);
}
.save-sheet__error {
  margin: 0;
  color: var(--danger);
  font-size: var(--text-sm);
}
.save-sheet__new {
  display: flex;
  flex-direction: column;
  gap: var(--space-3);
  padding-top: var(--space-3);
  border-top: 1px solid var(--border-dim);
}
.save-sheet__field {
  display: flex;
  flex-direction: column;
  gap: var(--space-1);
  font-size: var(--text-sm);
  font-weight: 600;
  color: var(--text-muted);
}
.save-sheet__select {
  padding: var(--space-2) var(--space-3);
  border: 1px solid var(--border);
  border-radius: var(--radius-md);
  background: var(--bg-raised);
  color: var(--text);
}
.save-sheet__actions {
  display: flex;
  justify-content: flex-end;
}
</style>

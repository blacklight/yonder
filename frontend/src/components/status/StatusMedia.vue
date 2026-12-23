<script setup lang="ts">
import { computed, ref, type CSSProperties } from "vue";
import { useI18n } from "vue-i18n";
import Modal from "@/components/ui/Modal.vue";
import { safeHttpUrl } from "@/utils/sanitize";
import MediaModal from "@/components/status/MediaModal.vue";
import AudioPlayer from "@/components/status/AudioPlayer.vue";
import VideoAttachment from "@/components/status/VideoAttachment.vue";
import type { MediaAttachment } from "@/api/entities";

const props = defineProps<{
  media: MediaAttachment[];
  sensitive: boolean;
}>();
const { t } = useI18n();

// Renderer-generated formula images (`yonder.math_source`) already
// appear inline in the post body — keep them out of the attachment
// gallery so they aren't duplicated.
const gallery = computed(() =>
  props.media.filter((m) => !m.yonder?.math_source),
);

const revealed = ref(false);
const altModal = ref<MediaAttachment | null>(null);
const viewerIndex = ref<number | null>(null);

// Width / height ratios, learned at runtime for media the backend has no
// dimensions for (videos ship `meta: {}`; remote images may lack `meta`
// too). `meta.original` wins when present.
const runtimeRatios = ref<Record<string, number>>({});

function setRatio(id: string, width: number, height: number) {
  if (width > 0 && height > 0)
    runtimeRatios.value = { ...runtimeRatios.value, [id]: width / height };
}

function onImgLoad(id: string, event: Event) {
  const img = event.target as HTMLImageElement;
  setRatio(id, img.naturalWidth, img.naturalHeight);
}

// Portrait media must not be stretched to the column width — the
// `max-height` cap would crop it top/bottom (`object-fit: cover`).
// With the ratio known, the box keeps the media's own aspect ratio.
function ratioOf(m: MediaAttachment): number | null {
  const o = m.meta?.original;
  const meta =
    o?.width && o?.height ? o.width / o.height : (o?.aspect ?? undefined);
  const ratio = meta ?? runtimeRatios.value[m.id];
  return ratio && Number.isFinite(ratio) ? ratio : null;
}

function isPortrait(m: MediaAttachment): boolean {
  const ratio = ratioOf(m);
  return ratio !== null && ratio < 1;
}

function ratioStyle(m: MediaAttachment): CSSProperties | undefined {
  const ratio = ratioOf(m);
  return isPortrait(m) ? { "--media-ratio": String(ratio) } : undefined;
}

// The badge sits over the media's bottom-right corner, which is where native
// <video controls> renders its fullscreen button. Move it out of the way for
// media whose own UI occupies that spot.
function altPlacement(type: MediaAttachment["type"]): string {
  if (type === "video") return "status-media__alt--top";
  if (type !== "image" && type !== "gifv") return "status-media__alt--below";
  return "";
}
</script>

<template>
  <div v-if="gallery.length" class="status-media">
    <div
      v-if="sensitive && !revealed"
      class="status-media__cover"
      data-testid="sensitive-cover"
    >
      <button
        type="button"
        class="status-media__reveal"
        @click="revealed = true"
      >
        {{ t("status.showSensitive") }}
      </button>
    </div>
    <div
      v-else
      class="status-media__grid"
      :class="`status-media__grid--${gallery.length}`"
    >
      <figure v-for="(m, i) in gallery" :key="m.id" class="status-media__item">
        <button
          v-if="m.type === 'image' || m.type === 'gifv'"
          type="button"
          class="status-media__img-btn"
          :aria-label="m.description ?? t('status.media.view')"
          @click="viewerIndex = i"
        >
          <img
            :src="m.preview_url ?? m.url"
            :alt="m.description ?? ''"
            class="status-media__img"
            :class="{ 'status-media__img--portrait': isPortrait(m) }"
            :style="ratioStyle(m)"
            @load="onImgLoad(m.id, $event)"
          />
        </button>
        <VideoAttachment
          v-else-if="m.type === 'video'"
          :media="m"
          class="status-media__img"
          :class="{ 'status-media__img--portrait': isPortrait(m) }"
          :style="ratioStyle(m)"
          @dimensions="(w, h) => setRatio(m.id, w, h)"
        />
        <AudioPlayer v-else-if="m.type === 'audio'" :media="m" />
        <a
          v-else
          :href="safeHttpUrl(m.url) ?? undefined"
          target="_blank"
          rel="noopener"
          >{{ m.description ?? m.url }}</a
        >
        <button
          v-if="m.description"
          type="button"
          class="status-media__alt"
          :class="altPlacement(m.type)"
          @click="altModal = m"
        >
          ALT
        </button>
      </figure>
    </div>
    <Modal
      v-if="altModal !== null"
      :title="t('status.altText')"
      @close="altModal = null"
    >
      <p>{{ altModal?.description }}</p>
    </Modal>
    <MediaModal
      v-if="viewerIndex !== null"
      :media="gallery"
      :initial-index="viewerIndex"
      @close="viewerIndex = null"
    />
  </div>
</template>

<style scoped>
/* `.status-media` carries no max-height — the box would stop growing
   while the grid's extra rows kept painting, overflowing onto the
   next status. Each attachment is capped on `.status-media__img`. */
.status-media__cover {
  padding: var(--space-5);
  background: var(--bg-sunken);
  border-radius: var(--radius-md);
  text-align: center;
}
.status-media__reveal {
  border: 1px solid var(--border);
  background: var(--bg-raised);
  border-radius: var(--radius-md);
  padding: var(--space-2) var(--space-4);
  color: var(--text);
  cursor: pointer;
  font: inherit;
}
.status-media__grid {
  display: grid;
  gap: var(--space-2);
  grid-template-columns: repeat(auto-fit, minmax(10rem, 1fr));
}
.status-media__item {
  margin: 0;
  position: relative;
}
.status-media__img-btn {
  display: block;
  width: 100%;
  border: 0;
  padding: 0;
  background: none;
  cursor: zoom-in;
}
.status-media__img {
  width: 100%;
  max-height: 30rem;
  /* fix the ratio */
  object-fit: cover;
  border-radius: var(--radius-md);
  display: block;
}
/* Portrait media keeps its own aspect ratio: stretching it to the
   column width would hit the height cap and crop it top/bottom. The
   ratio comes from `meta.original`, or at runtime from the loaded
   media (`--media-ratio` is set by the template). */
.status-media__img--portrait {
  width: auto;
  height: auto;
  max-width: 100%;
  max-height: 30rem;
  aspect-ratio: var(--media-ratio);
  object-fit: contain;
  margin-inline: auto;
}
.status-media__alt {
  position: absolute;
  bottom: var(--space-2);
  right: var(--space-2);
  border: 0;
  border-radius: var(--radius-sm);
  background: rgb(0 0 0 / 70%);
  color: #fff;
  font-size: var(--text-xs);
  font-weight: 700;
  padding: 2px 6px;
  cursor: pointer;
}
.status-media__alt--top {
  top: var(--space-2);
  bottom: auto;
}
.status-media__alt--below {
  position: static;
  display: block;
  margin: var(--space-1) 0 0 auto;
}
</style>

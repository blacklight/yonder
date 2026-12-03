<script setup lang="ts">
import Avatar from "@/components/ui/Avatar.vue";

withDefaults(
  defineProps<{
    headerUrl?: string | null;
    avatarUrl?: string | null;
    avatarName: string;
    grayscale?: boolean;
    /** Render imagery as buttons which emit `open-media`; otherwise static. */
    mediaViewable?: boolean;
    bannerLabel?: string;
    avatarLabel?: string;
  }>(),
  {
    headerUrl: null,
    avatarUrl: null,
    grayscale: false,
    mediaViewable: false,
    bannerLabel: undefined,
    avatarLabel: undefined,
  },
);

const emit = defineEmits<{ "open-media": [kind: "header" | "avatar"] }>();
</script>

<template>
  <header class="actor-hero">
    <slot name="notice" />
    <template v-if="headerUrl">
      <button
        v-if="mediaViewable"
        type="button"
        class="actor-hero__banner-btn"
        :aria-label="bannerLabel"
        @click="emit('open-media', 'header')"
      >
        <img
          :src="headerUrl"
          class="actor-hero__banner"
          :class="{ 'actor-hero__media--grayscale': grayscale }"
          alt=""
        />
      </button>
      <img
        v-else
        :src="headerUrl"
        class="actor-hero__banner"
        :class="{ 'actor-hero__media--grayscale': grayscale }"
        alt=""
      />
    </template>
    <div class="actor-hero__top">
      <button
        v-if="mediaViewable && avatarUrl"
        type="button"
        class="actor-hero__avatar actor-hero__avatar-btn"
        :aria-label="avatarLabel"
        @click="emit('open-media', 'avatar')"
      >
        <Avatar
          :src="avatarUrl"
          :name="avatarName"
          size="lg"
          :class="{ 'actor-hero__media--grayscale': grayscale }"
        />
      </button>
      <Avatar
        v-else
        :src="avatarUrl ?? undefined"
        :name="avatarName"
        size="lg"
        class="actor-hero__avatar"
        :class="{ 'actor-hero__media--grayscale': grayscale }"
      />
      <div v-if="$slots.actions" class="actor-hero__actions">
        <slot name="actions" />
      </div>
    </div>
    <slot />
  </header>
</template>

<style scoped>
.actor-hero__banner-btn {
  display: block;
  width: 100%;
  padding: 0;
  border: 0;
  background: none;
  cursor: pointer;
}
.actor-hero__banner {
  display: block;
  width: 100%;
  aspect-ratio: 3 / 1;
  max-height: 12rem;
  object-fit: cover;
  border-radius: var(--radius-lg);
  background: var(--bg-sunken);
}
.actor-hero__top {
  display: flex;
  align-items: flex-end;
  justify-content: space-between;
  flex-wrap: wrap;
  gap: var(--space-3);
  margin-top: var(--space-4);
}
.actor-hero__banner-btn + .actor-hero__top,
.actor-hero__banner + .actor-hero__top {
  margin-top: calc(-1 * var(--space-7));
}
.actor-hero__avatar {
  flex: none;
  margin-left: var(--space-2);
  border: 4px solid var(--bg);
}
.actor-hero__avatar-btn {
  display: inline-flex;
  padding: 0;
  border-radius: var(--radius-full);
  background: none;
  cursor: pointer;
}
.actor-hero__media--grayscale {
  filter: grayscale(1);
}
.actor-hero__actions {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: flex-end;
  gap: var(--space-2);
}
</style>

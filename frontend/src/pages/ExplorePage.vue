<script setup lang="ts">
import { computed, ref } from "vue";
import { useI18n } from "vue-i18n";
import Tabs from "@/components/ui/Tabs.vue";
import TimelinePage from "./TimelinePage.vue";

type ExploreTab = "trending" | "federated";

const { t } = useI18n();
const tab = ref<ExploreTab>("trending");
const tabs = computed(() => [
  { key: "trending" as const, label: t("explore.tabs.trending") },
  { key: "federated" as const, label: t("explore.tabs.federated") },
]);
</script>

<template>
  <section class="explore">
    <Tabs v-model="tab" :items="tabs" :label="t('explore.tabs.label')" />
    <TimelinePage
      v-if="tab === 'trending'"
      key="trending"
      timeline="trending"
      empty-key="trending"
    />
    <TimelinePage
      v-else
      key="federated"
      timeline="public"
      stream="public"
      empty-key="explore"
    />
  </section>
</template>

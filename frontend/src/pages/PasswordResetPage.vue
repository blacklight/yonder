<script setup lang="ts">
import { computed, ref } from "vue";
import { useI18n } from "vue-i18n";
import { useRoute, useRouter } from "vue-router";
import { resetPassword } from "@/api/accounts";
import { ApiError } from "@/api/errors";
import Button from "@/components/ui/Button.vue";
import Card from "@/components/ui/Card.vue";
import Input from "@/components/ui/Input.vue";

// Landing page for admin-generated `/auth/password-reset/:token`
// links. The token is only consumed when the user submits a new
// password, so mail scanners and browser prefetching can't burn it.
const { t } = useI18n();
const route = useRoute();
const router = useRouter();

const password = ref("");
const confirmPassword = ref("");
const pending = ref(false);
const complete = ref(false);
const error = ref("");

const token = computed(() =>
  typeof route.params.token === "string" ? route.params.token : "",
);

async function submit() {
  error.value = "";
  if (!token.value) {
    error.value = t("passwordReset.failed");
    return;
  }
  if (password.value.length < 8) {
    error.value = t("passwordReset.tooShort");
    return;
  }
  if (password.value !== confirmPassword.value) {
    error.value = t("passwordReset.passwordMismatch");
    return;
  }

  pending.value = true;
  try {
    await resetPassword(token.value, password.value);
    complete.value = true;
  } catch (e) {
    error.value = e instanceof ApiError ? e.message : t("passwordReset.failed");
  } finally {
    pending.value = false;
  }
}
</script>

<template>
  <Card class="password-reset">
    <template #header>{{ t("passwordReset.title") }}</template>
    <div v-if="complete" class="password-reset__body">
      <p role="status">{{ t("passwordReset.success") }}</p>
      <div>
        <Button @click="router.push({ name: 'sign-in' })">
          {{ t("passwordReset.signIn") }}
        </Button>
      </div>
    </div>
    <form v-else class="password-reset__body" @submit.prevent="submit">
      <p class="password-reset__hint">{{ t("passwordReset.hint") }}</p>
      <Input
        v-model="password"
        type="password"
        autocomplete="new-password"
        :label="t('passwordReset.password')"
        :disabled="pending"
        required
        autofocus
      />
      <Input
        v-model="confirmPassword"
        type="password"
        autocomplete="new-password"
        :label="t('passwordReset.confirmPassword')"
        :disabled="pending"
        required
      />
      <p v-if="error" class="password-reset__error" role="alert">{{ error }}</p>
      <div>
        <Button type="submit" :loading="pending">
          {{ t("passwordReset.submit") }}
        </Button>
      </div>
    </form>
  </Card>
</template>

<style scoped>
.password-reset {
  max-width: 28rem;
  margin: 0 auto;
}
.password-reset__body {
  display: flex;
  flex-direction: column;
  gap: var(--space-4);
}
.password-reset__body p {
  margin: 0;
}
.password-reset__hint {
  color: var(--text-muted);
  font-size: var(--text-sm);
}
.password-reset__error {
  color: var(--danger);
}
</style>

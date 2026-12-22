import { createRouter, createWebHistory } from "vue-router";
import type { RouterScrollBehavior } from "vue-router";
import { i18n } from "@/i18n";
import { clearRobotsNoindex } from "@/utils/robots";
import { useAuthStore } from "@/stores/auth";
import { useInstanceStore } from "@/stores/instance";
import HomePage from "@/pages/HomePage.vue";

declare module "vue-router" {
  interface RouteMeta {
    requiresAuth?: boolean;
    /** Minimum staff role: `moderator` admits moderators and admins. */
    requiresRole?: "moderator" | "admin";
    /** Page sets `document.title` itself once async data resolves. */
    dynamicTitle?: boolean;
    /** Standalone page served inside embed iframes — no app chrome. */
    embed?: boolean;
  }
}

/** Event pages are off entirely when `events.enabled = false`. */
async function requireEventsEnabled() {
  const instance = useInstanceStore();
  await instance.ensure();
  return instance.eventsEnabled ? true : { name: "home" };
}

/** Collection pages exist only when the server advertises the feature. */
async function requireCollectionsEnabled() {
  const instance = useInstanceStore();
  await instance.ensure();
  return instance.collectionsEnabled ? true : { name: "home" };
}

/** The profile directory exists only while at least one scope is enabled. */
async function requireDirectoryEnabled() {
  const instance = useInstanceStore();
  await instance.ensure();
  return instance.profileDirectoryEnabled ? true : { name: "home" };
}

export const scrollBehavior: RouterScrollBehavior = (
  to,
  _from,
  savedPosition,
) => {
  if (savedPosition) return savedPosition;
  if (to.hash) return { el: to.hash };
  return { left: 0, top: 0 };
};

export const router = createRouter({
  history: createWebHistory(),
  scrollBehavior,
  routes: [
    { path: "/", name: "home", component: HomePage },
    {
      path: "/login",
      name: "sign-in",
      component: () => import("@/pages/SignInPage.vue"),
    },
    {
      // Old links/bookmarks keep working.
      path: "/sign-in",
      redirect: { name: "sign-in" },
    },
    {
      path: "/register",
      name: "register",
      component: () => import("@/pages/RegisterPage.vue"),
    },
    {
      // OAuth consent for client apps — the backend serves the SPA
      // here for `Accept: text/html`; anonymous visitors bounce to
      // sign-in and come back with the query intact.
      path: "/oauth/authorize",
      name: "oauth-authorize",
      component: () => import("@/pages/OAuthAuthorizePage.vue"),
      meta: { requiresAuth: true },
    },
    {
      // Swagger-UI is served by the backend at /swagger-ui/ — bounce
      // out of the SPA so the trailing-slash path loads its assets.
      path: "/swagger-ui",
      name: "swagger-ui",
      // Never renders: the guard below reloads the page. Required
      // because a route record needs a view or a redirect.
      component: { render: () => null },
      beforeEnter: () => {
        window.location.assign("/swagger-ui/");
        return false;
      },
    },
    {
      path: "/home",
      name: "home-timeline",
      component: () => import("@/pages/TimelinePage.vue"),
      props: { timeline: "home", stream: "user", emptyKey: "home" },
      meta: { requiresAuth: true },
    },
    {
      path: "/local",
      name: "local",
      component: () => import("@/pages/TimelinePage.vue"),
      props: {
        timeline: "public:local",
        stream: "public:local",
        emptyKey: "local",
      },
    },
    {
      path: "/explore",
      name: "explore",
      component: () => import("@/pages/ExplorePage.vue"),
    },
    {
      path: "/directory",
      name: "directory",
      component: () => import("@/pages/DirectoryPage.vue"),
      beforeEnter: requireDirectoryEnabled,
    },
    {
      // Threadiverse groups directory — plus the viewer's followed
      // threads on its second tab.
      path: "/groups",
      name: "groups",
      component: () => import("@/pages/GroupsPage.vue"),
      meta: { dynamicTitle: true },
    },
    {
      // `/c/name` / `/c/name@domain` — the canonical community URL.
      path: "/c/:acct",
      name: "group-acct",
      component: () => import("@/pages/GroupPage.vue"),
      meta: { dynamicTitle: true },
    },
    {
      // Numeric group route used by directory cards and API ids.
      path: "/groups/:id(\\d+)",
      name: "group",
      component: () => import("@/pages/GroupPage.vue"),
      props: { forum: true },
      meta: { dynamicTitle: true },
    },
    {
      path: "/tags",
      name: "tags",
      component: () => import("@/pages/TagsPage.vue"),
    },
    {
      // Old stub path — the page moved to `/tags`.
      path: "/hashtags",
      redirect: { name: "tags" },
    },
    {
      // Tag names carry no dots — a dotted segment is a feed
      // document (`/tags/{t}.rss|atom`) handled by the feed route.
      path: "/tags/:name([^.]+)",
      name: "tag",
      component: () => import("@/pages/TimelinePage.vue"),
      props: (r) => ({
        timeline: `hashtag:${r.params.name}`,
        stream: `hashtag:${r.params.name}`,
        emptyKey: "tag",
      }),
    },
    {
      // List ids are numeric — `/lists/{id}.rss|atom` is a feed
      // document handled by the feed route.
      path: "/lists/:id(\\d+)",
      name: "list",
      component: () => import("@/pages/TimelinePage.vue"),
      props: (r) => ({
        timeline: `list:${r.params.id}`,
        stream: `list:${r.params.id}`,
        emptyKey: "list",
      }),
      meta: { requiresAuth: true },
    },
    {
      path: "/compose",
      name: "compose",
      component: () => import("@/pages/ComposePage.vue"),
      meta: { requiresAuth: true },
    },
    {
      // Mastodon's /about layout — instance metadata, rules and
      // moderated servers, all anonymous-eligible.
      path: "/about",
      name: "about",
      component: () => import("@/pages/AboutPage.vue"),
    },
    {
      path: "/search",
      name: "search",
      component: () => import("@/pages/SearchPage.vue"),
    },
    {
      path: "/statuses/:id",
      name: "status",
      component: () => import("@/pages/StatusPage.vue"),
      props: true,
    },
    {
      // Standalone embeddable status — the <iframe>/<script> target
      // copied out of the card's "Embed" dialog. No app chrome, no
      // auth requirement (public/unlisted posts fetch anonymously).
      path: "/statuses/:id/embed",
      name: "status-embed",
      component: () => import("@/pages/StatusEmbedPage.vue"),
      props: true,
      meta: { embed: true },
    },
    {
      path: "/statuses/:id/boosts",
      name: "status-boosts",
      component: () => import("@/pages/StatusInteractionsPage.vue"),
      props: (route) => ({ id: route.params.id, kind: "boosts" }),
    },
    {
      path: "/statuses/:id/quotes",
      name: "status-quotes",
      component: () => import("@/pages/StatusInteractionsPage.vue"),
      props: (route) => ({ id: route.params.id, kind: "quotes" }),
    },
    {
      path: "/statuses/:id/favourites",
      name: "status-favourites",
      component: () => import("@/pages/StatusInteractionsPage.vue"),
      props: (route) => ({ id: route.params.id, kind: "likes" }),
    },
    {
      path: "/events",
      name: "events",
      component: () => import("@/pages/EventsPage.vue"),
      meta: { requiresAuth: true },
      beforeEnter: requireEventsEnabled,
    },
    {
      path: "/events/discover",
      name: "events-discover",
      component: () => import("@/pages/EventsDiscoverPage.vue"),
      // Public, but still gated on `events.enabled` like every other
      // event surface (docs/events.md).
      beforeEnter: requireEventsEnabled,
    },
    {
      path: "/notifications",
      name: "notifications",
      component: () => import("@/pages/NotificationsPage.vue"),
      meta: { requiresAuth: true },
    },
    {
      path: "/messages",
      name: "messages",
      component: () => import("@/pages/ConversationsPage.vue"),
      meta: { requiresAuth: true },
    },
    {
      path: "/messages/:id",
      name: "conversation",
      component: () => import("@/pages/ConversationThreadPage.vue"),
      props: true,
      meta: { requiresAuth: true },
    },
    {
      path: "/favourites",
      name: "favourites",
      component: () => import("@/pages/StatusListPage.vue"),
      props: { feed: "favourites" },
      meta: { requiresAuth: true },
    },
    {
      path: "/bookmarks",
      name: "bookmarks",
      component: () => import("@/pages/StatusListPage.vue"),
      props: { feed: "bookmarks" },
      meta: { requiresAuth: true },
    },
    {
      path: "/collections",
      name: "collections",
      component: () => import("@/pages/CollectionsPage.vue"),
      beforeEnter: requireCollectionsEnabled,
      meta: { requiresAuth: true },
    },
    {
      path: "/collections/:id",
      name: "collection",
      component: () => import("@/pages/CollectionsPage.vue"),
      beforeEnter: requireCollectionsEnabled,
      meta: { dynamicTitle: true },
    },
    {
      path: "/lists",
      name: "lists",
      component: () => import("@/pages/ListsPage.vue"),
      meta: { requiresAuth: true },
    },
    {
      path: "/moderation",
      name: "moderation",
      component: () => import("@/pages/moderation/ModerationReportsPage.vue"),
      meta: { requiresAuth: true, requiresRole: "moderator" },
    },
    {
      path: "/moderation/reports/:id",
      name: "moderation-report",
      component: () => import("@/pages/moderation/ModerationReportPage.vue"),
      props: true,
      meta: { requiresAuth: true, requiresRole: "moderator" },
    },
    {
      path: "/admin",
      component: () => import("@/pages/admin/AdminLayout.vue"),
      meta: { requiresAuth: true, requiresRole: "admin" },
      children: [
        { path: "", name: "admin", redirect: { name: "admin-general" } },
        {
          path: "general",
          name: "admin-general",
          component: () => import("@/pages/admin/AdminSettingsPage.vue"),
          props: {
            titleKey: "admin.nav.general",
            sections: ["auth", "admin", "timelines"],
            // PROMPT "General" keys that live in other sections —
            // they appear here *and* on their own page.
            extraKeys: [
              "content.max_post_length",
              "instance.directory_enabled",
              "instance.directory_local_enabled",
              "instance.directory_excluded_domains",
            ],
          },
        },
        {
          path: "instance",
          name: "admin-instance",
          component: () => import("@/pages/admin/AdminSettingsPage.vue"),
          props: {
            titleKey: "admin.nav.instance",
            sections: ["instance", "i18n"],
          },
        },
        {
          path: "content",
          name: "admin-content",
          component: () => import("@/pages/admin/AdminSettingsPage.vue"),
          props: {
            titleKey: "admin.nav.content",
            sections: ["content"],
          },
        },
        {
          path: "federation",
          name: "admin-federation",
          component: () => import("@/pages/admin/AdminSettingsPage.vue"),
          props: {
            titleKey: "admin.nav.federation",
            sections: ["federation"],
          },
        },
        {
          path: "media",
          name: "admin-media",
          component: () => import("@/pages/admin/AdminSettingsPage.vue"),
          props: { titleKey: "admin.nav.media", sections: ["media"] },
        },
        {
          path: "email",
          name: "admin-email",
          component: () => import("@/pages/admin/AdminEmailPage.vue"),
        },
        {
          path: "polls",
          name: "admin-polls",
          component: () => import("@/pages/admin/AdminSettingsPage.vue"),
          props: { titleKey: "admin.nav.polls", sections: ["polls"] },
        },
        {
          path: "http",
          name: "admin-http",
          component: () => import("@/pages/admin/AdminHttpPage.vue"),
        },
        {
          path: "rate-limits",
          name: "admin-rate-limits",
          component: () => import("@/pages/admin/AdminSettingsPage.vue"),
          props: {
            titleKey: "admin.nav.rateLimits",
            sections: ["rate_limit"],
          },
        },
        {
          path: "search",
          name: "admin-search",
          component: () => import("@/pages/admin/AdminSettingsPage.vue"),
          props: { titleKey: "admin.nav.search", sections: ["search"] },
        },
        {
          // Read-only sections (server/database/redis/jobs reject
          // overlay writes) — listed so admins can see effective
          // values, sources and restart requirements.
          path: "server",
          name: "admin-server",
          component: () => import("@/pages/admin/AdminSettingsPage.vue"),
          props: {
            titleKey: "admin.nav.server",
            sections: ["server", "database", "redis", "jobs"],
          },
        },
        {
          path: "users",
          name: "admin-users",
          component: () => import("@/pages/admin/AdminUsersPage.vue"),
        },
        {
          path: "users/:id",
          name: "admin-user",
          component: () => import("@/pages/admin/AdminUserPage.vue"),
          props: true,
        },
        {
          path: "relays",
          name: "admin-relays",
          component: () => import("@/pages/admin/AdminRelaysPage.vue"),
        },
        {
          path: "domain-blocks",
          name: "admin-domain-blocks",
          component: () => import("@/pages/admin/AdminDomainBlocksPage.vue"),
        },
        {
          path: "emojis",
          name: "admin-emojis",
          component: () => import("@/pages/admin/AdminEmojisPage.vue"),
        },
        {
          path: "frontends",
          name: "admin-frontends",
          component: () => import("@/pages/admin/AdminFrontendsPage.vue"),
        },
        {
          path: "audit",
          name: "admin-audit",
          component: () => import("@/pages/admin/AdminAuditPage.vue"),
        },
      ],
    },
    {
      // `/@user` / `/@user@domain` — the canonical profile URL.
      path: "/@:acct",
      name: "profile-acct",
      component: () => import("@/pages/ProfilePage.vue"),
      // Title is the account's display name, known only after lookup.
      meta: { dynamicTitle: true },
    },
    {
      path: "/@:acct/followers",
      name: "profile-followers",
      component: () => import("@/pages/FollowListPage.vue"),
      props: { direction: "followers" },
      meta: { dynamicTitle: true },
    },
    {
      path: "/@:acct/following",
      name: "profile-following",
      component: () => import("@/pages/FollowListPage.vue"),
      props: { direction: "following" },
      meta: { dynamicTitle: true },
    },
    {
      // `/@user/{id}` — the `statuses.url` web form; the id is
      // authoritative, the acct decorative (Mastodon permalink shape).
      path: "/@:acct/:id(\\d+)",
      name: "status-acct",
      component: () => import("@/pages/StatusPage.vue"),
      props: true,
    },
    {
      // Numeric ids resolve on this alias only — `/@123` is a valid handle.
      path: "/accounts/:id",
      name: "profile-id",
      component: () => import("@/pages/ProfilePage.vue"),
      meta: { dynamicTitle: true },
    },
    {
      path: "/profile",
      name: "profile",
      component: () => import("@/pages/ProfilePage.vue"),
      // Waits for `auth.restore()` before resolving — a persisted
      // token may not have an account yet, so never redirect to
      // `/@undefined`.
      beforeEnter: async () => {
        const auth = useAuthStore();
        if (!auth.isLoggedIn) return { name: "sign-in" };
        await auth.restore();
        return auth.account ? `/@${auth.account.acct}` : true;
      },
    },
    {
      path: "/settings",
      name: "settings",
      component: () => import("@/pages/SettingsPage.vue"),
    },
    {
      path: "/settings/profile",
      name: "settings-profile",
      component: () => import("@/pages/settings/ProfileSettingsPage.vue"),
      meta: { requiresAuth: true },
    },
    {
      path: "/settings/notifications",
      name: "settings-notifications",
      component: () => import("@/pages/settings/NotificationsSettingsPage.vue"),
      meta: { requiresAuth: true },
    },
    {
      path: "/settings/security",
      name: "settings-security",
      component: () => import("@/pages/settings/SecuritySettingsPage.vue"),
      meta: { requiresAuth: true },
    },
    {
      path: "/settings/filters",
      name: "settings-filters",
      component: () => import("@/pages/settings/FiltersSettingsPage.vue"),
      meta: { requiresAuth: true },
    },
    {
      path: "/settings/tokens",
      name: "settings-tokens",
      component: () => import("@/pages/settings/TokensSettingsPage.vue"),
      meta: { requiresAuth: true },
    },
    {
      path: "/settings/invites",
      name: "settings-invites",
      component: () => import("@/pages/settings/InvitesSettingsPage.vue"),
      meta: { requiresAuth: true },
    },
    {
      path: "/settings/data",
      name: "settings-data",
      component: () => import("@/pages/settings/DataSettingsPage.vue"),
      meta: { requiresAuth: true },
    },
    {
      path: "/settings/migration",
      name: "settings-migration",
      component: () => import("@/pages/settings/MigrationSettingsPage.vue"),
      meta: { requiresAuth: true },
    },
    {
      path: "/settings/moderation",
      name: "settings-moderation",
      component: () => import("@/pages/settings/ModerationSettingsPage.vue"),
      meta: { requiresAuth: true },
    },
    {
      // Suspended-account surface: export controls + logout only.
      path: "/restricted",
      name: "restricted",
      component: () => import("@/pages/settings/RestrictedAccountPage.vue"),
      meta: { requiresAuth: true },
    },
    {
      // Invite links land on registration with the code prefilled —
      // `POST /api/v1/accounts` consumes it server-side.
      path: "/invite/:code",
      name: "invite",
      redirect: (to) => ({
        name: "register",
        query: { invite: to.params.code },
      }),
    },
    {
      // The emailed verification link lands here; the page POSTs the
      // token so a mail-scanner prefetch can't burn it.
      path: "/verify-email/:token",
      name: "verify-email",
      component: () => import("@/pages/VerifyEmailPage.vue"),
    },
    {
      // Admin-generated reset link. Redemption is deliberately a
      // user-submitted POST (not page load), so prefetching the link
      // can't consume the single-use token.
      path: "/auth/password-reset/:token",
      name: "password-reset",
      component: () => import("@/pages/PasswordResetPage.vue"),
    },
    {
      path: "/webmentions/source/:id(\\d+)",
      name: "webmention-source",
      redirect: (to) => ({
        name: "status",
        params: { id: to.params.id },
      }),
    },
    {
      // `*.atom`/`*.rss` documents are served by the backend — if the
      // SPA shell was loaded for one (dev server, or a service worker
      // that predates the fallback denylist), bounce to the real URL
      // instead of rendering the not-found page.
      path: "/:feedPath(.*\\.atom|.*\\.rss)",
      name: "feed",
      component: { render: () => null },
      beforeEnter: (to) => {
        window.location.assign(to.fullPath);
        return false;
      },
    },
    {
      path: "/:pathMatch(.*)*",
      name: "not-found",
      component: () => import("@/pages/NotFoundPage.vue"),
    },
  ],
});

// Routes carrying `meta.requiresAuth` bounce anonymous visitors to
// the sign-in page with a `redirect` back-reference. `meta.requiresRole`
// additionally waits for `auth.restore()` (the role is not persisted, so
// a reload has no role until verify_credentials returns) and sends
// under-privileged users home. The backend remains the authority.
router.beforeEach(async (to) => {
  const auth = useAuthStore();
  if (to.meta.requiresAuth && !auth.isLoggedIn) {
    return {
      name: "sign-in",
      query: { redirect: to.fullPath },
    };
  }
  // A restricted (suspended-account) session reaches `/restricted`
  // only — every other surface would 403 anyway.
  if (auth.restricted && to.name !== "restricted") {
    return { name: "restricted" };
  }
  if (!auth.restricted && to.name === "restricted") {
    return { name: "settings" };
  }
  // Personal-instance mode (`instance.single_user`): visitors without a
  // working session land on the configured profile instead of the
  // public feed. `restore()` is a no-op for anonymous/restricted
  // sessions and for accounts already loaded; a revoked token is
  // cleared by the 401 and counts as anonymous here.
  if (to.name === "home") {
    await auth.restore();
    if (!auth.isLoggedIn) {
      const instance = useInstanceStore();
      await instance.ensure();
      const single = instance.singleUser;
      if (single) return `/@${encodeURIComponent(single)}`;
    }
  }
  if (to.meta.requiresRole) {
    await auth.restore();
    const allowed =
      to.meta.requiresRole === "admin" ? auth.isAdmin : auth.isStaff;
    if (!allowed) return { name: "home" };
  }
  return true;
});

router.afterEach((to) => {
  // A robots noindex tag belongs to the page that set it (the backend
  // injects it into the shell for noindex profiles/statuses; content
  // pages set it client-side) — drop it before the next page's own
  // watchers decide, so it can't go stale on client-side navigation.
  clearRobotsNoindex();
  if (to.meta.dynamicTitle) return;
  const key = `route.${String(to.name ?? "home")}.title`;
  const app = i18n.global.t("app.name");
  const page = i18n.global.te(key) ? i18n.global.t(key) : "";
  document.title = page ? `${page} — ${app}` : app;
});

import { describe, expect, it, vi, beforeEach } from "vitest";
import { DOMWrapper, flushPromises } from "@vue/test-utils";
import { mountWith } from "@/test/render";
import { useAuthStore } from "@/stores/auth";
import { useInstanceStore } from "@/stores/instance";
import ProfilePage from "./ProfilePage.vue";
import { ApiError } from "@/api/errors";
import type { Account, Status } from "@/api/entities";
import type { Collection } from "@/api/entities";

vi.mock("@/api/accounts", async (orig) => {
  const m = await orig<typeof import("@/api/accounts")>();
  return {
    ...m,
    lookup: vi.fn(),
    getAccount: vi.fn(),
    accountStatuses: vi.fn(),
    getRelationships: vi.fn(),
    getAccountLists: vi.fn(),
    syncRemoteAccount: vi.fn(),
  };
});
vi.mock("@/api/lists", async (orig) => {
  const m = await orig<typeof import("@/api/lists")>();
  return {
    ...m,
    listLists: vi.fn(),
    createList: vi.fn(),
    addListMembers: vi.fn(),
    removeListMembers: vi.fn(),
  };
});
vi.mock("@/api/admin", async (orig) => {
  const m = await orig<typeof import("@/api/admin")>();
  return { ...m, adminAccountAction: vi.fn(), setRole: vi.fn() };
});
vi.mock("@/api/adminUsers", async (orig) => {
  const m = await orig<typeof import("@/api/adminUsers")>();
  return { ...m, reverseAdminAction: vi.fn() };
});
const listEventsMock = vi.fn();
vi.mock("@/api/events", () => ({
  listEvents: (...a: unknown[]) => listEventsMock(...a),
  cursorOf: (url?: string) =>
    url
      ? (new URL(url, location.origin).searchParams.get("cursor") ?? undefined)
      : undefined,
}));
vi.mock("@/api/collections", async (orig) => {
  const m = await orig<typeof import("@/api/collections")>();
  return { ...m, accountCollections: vi.fn() };
});
import {
  lookup,
  getAccount,
  accountStatuses,
  getRelationships,
  getAccountLists,
  syncRemoteAccount,
} from "@/api/accounts";
import {
  listLists,
  createList,
  addListMembers,
  removeListMembers,
} from "@/api/lists";
import { adminAccountAction } from "@/api/admin";
import { reverseAdminAction } from "@/api/adminUsers";
import { accountCollections } from "@/api/collections";

class FakeObserver {
  static last: FakeObserver;
  cb: IntersectionObserverCallback;
  constructor(cb: IntersectionObserverCallback) {
    this.cb = cb;
    FakeObserver.last = this;
  }
  observe() {}
  unobserve() {}
  disconnect() {}
  intersect() {
    this.cb(
      [{ isIntersecting: true } as IntersectionObserverEntry],
      this as never,
    );
  }
}
vi.stubGlobal("IntersectionObserver", FakeObserver);

// The menu list teleports to <body> — query it at document level.
// Open menus from earlier tests linger, so assertions on the current
// page's menu should use the *last* [role='menu'] in the document.
const lastMenuItems = () => {
  const menus = document.querySelectorAll<HTMLElement>("[role='menu']");
  const last = menus[menus.length - 1];
  return last
    ? [...last.querySelectorAll<HTMLElement>("[role='menuitem']")].map(
        (el) => new DOMWrapper(el),
      )
    : [];
};
const menuItems = () =>
  [...document.querySelectorAll<HTMLElement>("[role='menuitem']")].map(
    (el) => new DOMWrapper(el),
  );

function account(partial: Partial<Account>): Account {
  return {
    id: "1",
    username: "alice",
    acct: "alice",
    display_name: "Alice",
    note: "",
    url: "https://example.org/@alice",
    avatar: "",
    header: "",
    locked: false,
    bot: false,
    created_at: new Date().toISOString(),
    followers_count: 0,
    following_count: 0,
    statuses_count: 0,
    fields: [],
    emojis: [],
    moved: null,
    ...partial,
  };
}

function status(over: Partial<Status> = {}): Status {
  return {
    id: "10",
    uri: "https://example.org/s/10",
    url: "https://example.org/s/10",
    account: account({ id: "1" }) as Status["account"],
    content: "<p>regular</p>",
    created_at: new Date().toISOString(),
    edited_at: null,
    visibility: "public",
    sensitive: false,
    spoiler_text: "",
    media_attachments: [],
    mentions: [],
    tags: [],
    emojis: [],
    card: null,
    poll: null,
    application: null,
    language: "en",
    in_reply_to_id: null,
    in_reply_to_account_id: null,
    reblog: null,
    replies_count: 0,
    reblogs_count: 0,
    favourites_count: 0,
    quotes_count: 0,
    quote_id: null,
    quote: null,
    reblogged: false,
    favourited: false,
    bookmarked: false,
    pinned: false,
    muted: false,
    pleroma: { emoji_reactions: [] },
    ...over,
  } as Status;
}

function collection(over: Partial<Collection> = {}): Collection {
  return {
    id: "11",
    title: "Recipes",
    description: null,
    visibility: "public",
    curation: "closed",
    sensitive: false,
    items_count: 2,
    created_at: new Date().toISOString(),
    updated_at: new Date().toISOString(),
    account: account({}),
    source: "local",
    subscribed: null,
    ...over,
  };
}

async function openProfile(path: string) {
  const { wrapper, router } = mountWith(ProfilePage);
  await router.push(path);
  await flushPromises();
  return wrapper;
}

describe("ProfilePage", () => {
  beforeEach(() => {
    vi.restoreAllMocks();
    vi.mocked(lookup).mockReset();
    vi.mocked(accountStatuses).mockReset();
    vi.mocked(accountStatuses).mockResolvedValue({ items: [] });
    vi.mocked(getRelationships).mockReset();
    vi.mocked(getRelationships).mockResolvedValue([]);
    vi.mocked(getAccountLists).mockReset();
    vi.mocked(getAccountLists).mockResolvedValue([]);
    vi.mocked(listLists).mockReset();
    vi.mocked(listLists).mockResolvedValue([]);
    vi.mocked(addListMembers).mockReset();
    vi.mocked(removeListMembers).mockReset();
    vi.mocked(createList).mockReset();
    vi.mocked(getAccount).mockReset();
    vi.mocked(adminAccountAction).mockReset();
    vi.mocked(reverseAdminAction).mockReset();
    vi.mocked(syncRemoteAccount).mockReset();
    vi.mocked(syncRemoteAccount).mockResolvedValue({
      imported: 3,
      scanned: 5,
      pages: 1,
      complete: true,
    });
    listEventsMock.mockReset();
    listEventsMock.mockResolvedValue({ items: [], next: undefined });
    vi.mocked(accountCollections).mockReset();
    vi.mocked(accountCollections).mockResolvedValue([]);
    document.title = "";
  });

  it("titles the page with the display name and handle", async () => {
    vi.mocked(lookup).mockResolvedValue(
      account({ acct: "alice@example.org", display_name: "Alice" }),
    );
    await openProfile("/@alice@example.org");
    expect(document.title).toBe("Alice (@alice@example.org) — Yonder");
  });

  it("falls back to the username when display_name is blank", async () => {
    vi.mocked(lookup).mockResolvedValue(
      account({ username: "alice", display_name: "" }),
    );
    await openProfile("/@alice");
    expect(document.title).toBe("alice (@alice) — Yonder");
  });

  it("titles a missing profile with the generic profile label", async () => {
    vi.mocked(lookup).mockRejectedValue(new ApiError("Record not found", 404));
    await openProfile("/@ghost");
    expect(document.title).toBe("Profile — Yonder");
  });

  it("redirects a group actor from /@… to the canonical /c/… surface", async () => {
    vi.mocked(lookup).mockResolvedValue(
      account({ acct: "rust@example.org", group: true }),
    );
    const { router } = mountWith(ProfilePage);
    await router.push("/@rust@example.org");
    await flushPromises();
    expect(router.currentRoute.value.name).toBe("group-acct");
    expect(router.currentRoute.value.params.acct).toBe("rust@example.org");
  });

  it("keeps a person account on the /@… profile surface", async () => {
    vi.mocked(lookup).mockResolvedValue(
      account({ acct: "alice@example.org", group: false }),
    );
    const { router } = mountWith(ProfilePage);
    await router.push("/@alice@example.org");
    await flushPromises();
    expect(router.currentRoute.value.name).toBe("profile-acct");
  });

  it("renders a raw-URL field with the scheme stripped for display", async () => {
    vi.mocked(lookup).mockResolvedValue(
      account({
        fields: [{ name: "Site", value: "https://ar.al/", verified_at: null }],
      }),
    );
    const wrapper = await openProfile("/@alice");
    const link = wrapper.find(".profile__fields dd a");
    expect(link.exists()).toBe(true);
    expect(link.attributes("href")).toBe("https://ar.al/");
    expect(link.text()).toBe("ar.al");
  });

  it("renders an anchor-valued field as a link, keeping its label", async () => {
    vi.mocked(lookup).mockResolvedValue(
      account({
        fields: [
          {
            name: "Site",
            value: '<a href="https://small-tech.org" rel="me">Small Tech</a>',
            verified_at: null,
          },
        ],
      }),
    );
    const wrapper = await openProfile("/@alice");
    const link = wrapper.find(".profile__fields dd a");
    expect(link.attributes("href")).toBe("https://small-tech.org/");
    expect(link.text()).toBe("Small Tech");
  });

  it("strips the scheme when an anchor's own text is the URL", async () => {
    vi.mocked(lookup).mockResolvedValue(
      account({
        fields: [
          {
            name: "Site",
            value:
              '<a href="https://kitten.small-web.org">https://kitten.small-web.org</a>',
            verified_at: null,
          },
        ],
      }),
    );
    const wrapper = await openProfile("/@alice");
    const link = wrapper.find(".profile__fields dd a");
    expect(link.attributes("href")).toBe("https://kitten.small-web.org/");
    expect(link.text()).toBe("kitten.small-web.org");
  });

  it("renders a fediverse handle field value as a profile link", async () => {
    vi.mocked(lookup).mockResolvedValue(
      account({
        fields: [
          {
            name: "Main account",
            value: "@fabio@manganiello.eu",
            verified_at: null,
          },
        ],
      }),
    );
    const wrapper = await openProfile("/@alice");
    const link = wrapper.find(".profile__fields dd a");
    expect(link.attributes("href")).toBe("https://manganiello.eu/@fabio");
    expect(link.text()).toBe("@fabio@manganiello.eu");
    expect(link.attributes("target")).toBe("_blank");
  });

  it("shows the fully-qualified handle on remote profiles", async () => {
    vi.mocked(lookup).mockResolvedValue(account({ acct: "alice@example.org" }));
    const wrapper = await openProfile("/@alice@example.org");
    expect(wrapper.get(".profile__handle-text").text()).toBe(
      "@alice@example.org",
    );
  });

  it("qualifies local handles with the instance domain", async () => {
    const instance = useInstanceStore();
    instance.entity = { domain: "test.example" } as never;
    vi.mocked(lookup).mockResolvedValue(account({ acct: "alice" }));
    const wrapper = await openProfile("/@alice");
    expect(wrapper.get(".profile__handle-text").text()).toBe(
      "@alice@test.example",
    );
  });

  it("copies the fully-qualified handle to the clipboard", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.assign(navigator, { clipboard: { writeText } });
    const instance = useInstanceStore();
    instance.entity = { domain: "test.example" } as never;
    vi.mocked(lookup).mockResolvedValue(account({ acct: "alice" }));
    const wrapper = await openProfile("/@alice");
    const btn = wrapper.get(".profile__handle-copy");
    await btn.trigger("click");
    await flushPromises();
    expect(writeText).toHaveBeenCalledWith("@alice@test.example");
    expect(btn.attributes("aria-label")).toBe("Copied");
  });

  it("links local profiles to their public feed", async () => {
    vi.mocked(lookup).mockResolvedValue(
      account({ acct: "alice", username: "alice" }),
    );
    const wrapper = await openProfile("/@alice");
    const feed = wrapper.get(".profile__handle-feed");
    expect(feed.attributes("href")).toBe("/users/alice.rss");
  });

  it("hides the feed link on remote profiles", async () => {
    vi.mocked(lookup).mockResolvedValue(
      account({ acct: "alice@example.org", username: "alice" }),
    );
    const wrapper = await openProfile("/@alice@example.org");
    expect(wrapper.find(".profile__handle-feed").exists()).toBe(false);
  });

  it("shows the account's joined month and year", async () => {
    vi.mocked(lookup).mockResolvedValue(
      account({ created_at: "2019-04-15T12:00:00Z" }),
    );
    const wrapper = await openProfile("/@alice");
    const joined = wrapper.get(".profile__joined");
    expect(joined.text()).toContain("April 2019");
    // The full timestamp stays available as the hover tooltip.
    expect(joined.attributes("title")).toContain("2019");
  });

  it("hides the joined line when created_at is unparseable", async () => {
    vi.mocked(lookup).mockResolvedValue(account({ created_at: "not-a-date" }));
    const wrapper = await openProfile("/@alice");
    expect(wrapper.find(".profile__joined").exists()).toBe(false);
  });

  it("renders an email field value as a mailto link", async () => {
    vi.mocked(lookup).mockResolvedValue(
      account({
        fields: [
          { name: "Mail", value: "alice@example.org", verified_at: null },
        ],
      }),
    );
    const wrapper = await openProfile("/@alice");
    const link = wrapper.find(".profile__fields dd a");
    expect(link.attributes("href")).toBe("mailto:alice@example.org");
    expect(link.text()).toBe("alice@example.org");
    expect(link.attributes("target")).toBeUndefined();
  });

  it("expands :shortcode: in field names from account emojis", async () => {
    vi.mocked(lookup).mockResolvedValue(
      account({
        emojis: [
          {
            shortcode: "platypush",
            url: "https://e.test/platypush.png",
            visible_in_picker: true,
          },
        ],
        fields: [
          {
            name: ":platypush: Platypush",
            value: "https://platypush.tech",
            verified_at: null,
          },
        ],
      }),
    );
    const wrapper = await openProfile("/@alice");
    const img = wrapper.get(".profile__fields dt img.emoji");
    expect(img.attributes("src")).toBe("https://e.test/platypush.png");
    expect(img.attributes("alt")).toBe(":platypush:");
    expect(wrapper.get(".profile__fields dt").text()).toContain("Platypush");
  });

  it("expands :shortcode: inside a link-valued field's label", async () => {
    vi.mocked(lookup).mockResolvedValue(
      account({
        emojis: [
          {
            shortcode: "blob",
            url: "https://e.test/blob.png",
            visible_in_picker: true,
          },
        ],
        fields: [
          {
            name: "Site",
            value: '<a href="https://x.example">:blob: den</a>',
            verified_at: null,
          },
        ],
      }),
    );
    const wrapper = await openProfile("/@alice");
    const img = wrapper.get(".profile__fields dd a img.emoji");
    expect(img.attributes("src")).toBe("https://e.test/blob.png");
  });

  it("expands :shortcode: left in a non-link field value", async () => {
    vi.mocked(lookup).mockResolvedValue(
      account({
        emojis: [
          {
            shortcode: "blob",
            url: "https://e.test/blob.png",
            visible_in_picker: true,
          },
        ],
        fields: [
          { name: "Mood", value: "feeling :blob: today", verified_at: null },
        ],
      }),
    );
    const wrapper = await openProfile("/@alice");
    const img = wrapper.get(".profile__fields dd img.emoji");
    expect(img.attributes("src")).toBe("https://e.test/blob.png");
  });

  it("offers 'Open on <domain>' for remote accounts, opening their url", async () => {
    const auth = useAuthStore();
    auth.setToken("tk");
    auth.account = { id: "42" } as never;
    const openSpy = vi.spyOn(window, "open").mockImplementation(() => null);
    vi.mocked(lookup).mockResolvedValue(
      account({
        acct: "alice@example.org",
        url: "https://example.org/@alice",
      }),
    );
    const wrapper = await openProfile("/@alice@example.org");
    await wrapper.get(".menu__trigger").trigger("click");
    const item = menuItems().find((i) =>
      i.text().includes("Open on example.org"),
    );
    expect(item).toBeDefined();
    await item!.trigger("click");
    await flushPromises();
    expect(openSpy).toHaveBeenCalledWith(
      "https://example.org/@alice",
      "_blank",
      "noopener,noreferrer",
    );
  });

  it("has no 'Open on' entry for local accounts", async () => {
    const auth = useAuthStore();
    auth.setToken("tk");
    auth.account = { id: "42" } as never;
    vi.mocked(lookup).mockResolvedValue(account({ acct: "alice" }));
    const wrapper = await openProfile("/@alice");
    await wrapper.get(".menu__trigger").trigger("click");
    expect(menuItems().some((i) => i.text().includes("Open on"))).toBe(false);
  });

  it("marks destructive menu items as danger", async () => {
    const auth = useAuthStore();
    auth.setToken("tk");
    auth.account = { id: "42" } as never;
    vi.mocked(lookup).mockResolvedValue(account({ acct: "alice@example.org" }));
    const wrapper = await openProfile("/@alice@example.org");
    await wrapper.get(".menu__trigger").trigger("click");
    const items = menuItems();
    const byText = (s: string) => items.find((i) => i.text().trim() === s);
    for (const label of ["Mute", "Block", "Block domain", "Report"]) {
      expect(byText(label)?.classes()).toContain("menu__item--danger");
    }
    for (const label of ["Mention", "Note", "Open on example.org"]) {
      expect(byText(label)?.classes()).not.toContain("menu__item--danger");
    }
  });

  it("hides 'Make moderator' on remote profiles", async () => {
    const auth = useAuthStore();
    auth.setToken("tk");
    auth.account = { id: "42" } as never;
    auth.role = "admin";
    vi.mocked(lookup).mockResolvedValue(account({ acct: "alice@example.org" }));
    const wrapper = await openProfile("/@alice@example.org");
    await wrapper.get(".menu__trigger").trigger("click");
    const items = menuItems();
    expect(items.some((i) => i.text().includes("Make moderator"))).toBe(false);
    expect(items.some((i) => i.text().includes("Delete account"))).toBe(true);
  });

  it("shows 'Make moderator' on local profiles for admins", async () => {
    const auth = useAuthStore();
    auth.setToken("tk");
    auth.account = { id: "42" } as never;
    auth.role = "admin";
    vi.mocked(lookup).mockResolvedValue(account({ acct: "alice" }));
    const wrapper = await openProfile("/@alice");
    await wrapper.get(".menu__trigger").trigger("click");
    expect(menuItems().some((i) => i.text().includes("Make moderator"))).toBe(
      true,
    );
  });

  it("shows a verified marker on fields with verified_at", async () => {
    vi.mocked(lookup).mockResolvedValue(
      account({
        fields: [
          {
            name: "Site",
            value: "https://ar.al",
            verified_at: "2026-01-01T00:00:00Z",
          },
          { name: "Blog", value: "https://blog.example", verified_at: null },
        ],
      }),
    );
    const wrapper = await openProfile("/@alice");
    const cells = wrapper.findAll(".profile__fields dd");
    expect(cells).toHaveLength(2);
    expect(cells[0].classes()).toContain("profile__field--verified");
    expect(cells[0].find(".verified").exists()).toBe(true);
    expect(cells[1].classes()).not.toContain("profile__field--verified");
    expect(cells[1].find(".verified").exists()).toBe(false);
  });

  it("renders the private note on the profile when one is set", async () => {
    const auth = useAuthStore();
    auth.setToken("tk");
    auth.account = { id: "42" } as never;
    vi.mocked(lookup).mockResolvedValue(
      account({ id: "1", acct: "alice@example.org" }),
    );
    vi.mocked(getRelationships).mockResolvedValue([
      {
        id: "1",
        following: false,
        followed_by: false,
        blocking: false,
        muting: false,
        note: "Met at FOSDEM",
      } as never,
    ]);
    const wrapper = await openProfile("/@alice@example.org");
    const note = wrapper.find(".profile__note");
    expect(note.exists()).toBe(true);
    expect(note.find(".profile__note-title").text()).toContain("Private note");
    expect(note.find(".profile__note-text").text()).toBe("Met at FOSDEM");
  });

  it("hides the private note block when no note is set", async () => {
    const auth = useAuthStore();
    auth.setToken("tk");
    auth.account = { id: "42" } as never;
    vi.mocked(lookup).mockResolvedValue(
      account({ id: "1", acct: "alice@example.org" }),
    );
    vi.mocked(getRelationships).mockResolvedValue([
      {
        id: "1",
        following: false,
        followed_by: false,
        blocking: false,
        muting: false,
        note: "",
      } as never,
    ]);
    const wrapper = await openProfile("/@alice@example.org");
    expect(wrapper.find(".profile__note").exists()).toBe(false);
  });

  it("opens the note editor prefilled, with modal buttons in the footer", async () => {
    const auth = useAuthStore();
    auth.setToken("tk");
    auth.account = { id: "42" } as never;
    vi.mocked(lookup).mockResolvedValue(
      account({ id: "1", acct: "alice@example.org" }),
    );
    vi.mocked(getRelationships).mockResolvedValue([
      {
        id: "1",
        following: false,
        followed_by: false,
        blocking: false,
        muting: false,
        note: "Met at FOSDEM",
      } as never,
    ]);
    const wrapper = await openProfile("/@alice@example.org");
    await wrapper.find(".profile__note-head button").trigger("click");
    const input = document.querySelector<HTMLTextAreaElement>(
      ".modal__panel .profile__note-input",
    );
    expect(input?.value).toBe("Met at FOSDEM");
    const buttons = [...document.querySelectorAll(".modal__footer .btn")].map(
      (b) => b.textContent?.trim(),
    );
    expect(buttons).toEqual(["Cancel", "Save"]);
  });

  it("renders the pinned set first, marker only on the pinned card", async () => {
    vi.mocked(lookup).mockResolvedValue(account({}));
    vi.mocked(accountStatuses).mockImplementation((_id, q) =>
      Promise.resolve({
        items: q?.pinned
          ? [
              status({
                id: "9",
                pinned: true,
                content: "<p>pinned post</p>",
              }),
            ]
          : [status()],
      }),
    );
    const wrapper = await openProfile("/@alice");
    const cards = wrapper.findAll(".status-card");
    expect(cards).toHaveLength(2);
    // The pinned card leads and carries the marker; the same flag in
    // the chronological list gets none (Mastodon's profile rule).
    expect(cards[0].text()).toContain("pinned post");
    expect(cards[0].find(".status-card__pin").exists()).toBe(true);
    expect(cards[1].text()).toContain("regular");
    expect(cards[1].find(".status-card__pin").exists()).toBe(false);
    expect(
      vi.mocked(accountStatuses).mock.calls.some(([, q]) => q?.pinned === true),
    ).toBe(true);
  });

  it("opens a list picker with membership checkboxes", async () => {
    const auth = useAuthStore();
    auth.setToken("tk");
    auth.account = { id: "42" } as never;
    vi.mocked(lookup).mockResolvedValue(
      account({ id: "1", acct: "alice@example.org" }),
    );
    vi.mocked(listLists).mockResolvedValue([
      { id: "10", title: "Friends", replies_policy: "followed" },
      { id: "11", title: "Work", replies_policy: "followed" },
    ]);
    vi.mocked(getAccountLists).mockResolvedValue([
      { id: "10", title: "Friends", replies_policy: "followed" },
    ]);
    const wrapper = await openProfile("/@alice@example.org");
    await wrapper.get(".menu__trigger").trigger("click");
    await menuItems()
      .find((i) => i.text().includes("Add to list"))!
      .trigger("click");
    await flushPromises();

    const panel = [...document.querySelectorAll(".modal__panel")].at(-1)!;
    const rows = panel.querySelectorAll(".profile__list-row");
    expect(rows).toHaveLength(2);
    const boxes = [
      ...panel.querySelectorAll<HTMLInputElement>(
        ".profile__list-row input[type='checkbox']",
      ),
    ];
    expect(boxes[0].checked).toBe(true);
    expect(boxes[1].checked).toBe(false);
    expect(vi.mocked(getAccountLists)).toHaveBeenCalledWith("1");
  });

  it("adds and removes the account via the list picker", async () => {
    const auth = useAuthStore();
    auth.setToken("tk");
    auth.account = { id: "42" } as never;
    vi.mocked(lookup).mockResolvedValue(
      account({ id: "1", acct: "alice@example.org" }),
    );
    vi.mocked(listLists).mockResolvedValue([
      { id: "10", title: "Friends", replies_policy: "followed" },
    ]);
    vi.mocked(getAccountLists).mockResolvedValue([]);
    vi.mocked(addListMembers).mockResolvedValue({});
    vi.mocked(removeListMembers).mockResolvedValue({});
    const wrapper = await openProfile("/@alice@example.org");
    await wrapper.get(".menu__trigger").trigger("click");
    await menuItems()
      .find((i) => i.text().includes("Add to list"))!
      .trigger("click");
    await flushPromises();

    const panel = [...document.querySelectorAll(".modal__panel")].at(-1)!;
    const box = panel.querySelector<HTMLInputElement>(
      ".profile__list-row input[type='checkbox']",
    )!;
    box.click();
    await flushPromises();
    expect(vi.mocked(addListMembers)).toHaveBeenCalledWith("10", ["1"]);
    expect(box.checked).toBe(true);

    box.click();
    await flushPromises();
    expect(vi.mocked(removeListMembers)).toHaveBeenCalledWith("10", ["1"]);
    expect(box.checked).toBe(false);
  });

  it("points to list management when the viewer has no lists", async () => {
    const auth = useAuthStore();
    auth.setToken("tk");
    auth.account = { id: "42" } as never;
    vi.mocked(lookup).mockResolvedValue(
      account({ id: "1", acct: "alice@example.org" }),
    );
    vi.mocked(listLists).mockResolvedValue([]);
    vi.mocked(getAccountLists).mockResolvedValue([]);
    const wrapper = await openProfile("/@alice@example.org");
    await wrapper.get(".menu__trigger").trigger("click");
    await menuItems()
      .find((i) => i.text().includes("Add to list"))!
      .trigger("click");
    await flushPromises();

    const panel = [...document.querySelectorAll(".modal__panel")].at(-1)!;
    const empty = panel.querySelector(".profile__lists-empty");
    expect(empty?.textContent).toContain("don't have any lists");
    const link = empty?.querySelector("a");
    expect(link?.getAttribute("href")).toBe("/lists");
  });

  it("creates a list from the picker and adds the account to it", async () => {
    const auth = useAuthStore();
    auth.setToken("tk");
    auth.account = { id: "42" } as never;
    vi.mocked(lookup).mockResolvedValue(
      account({ id: "1", acct: "alice@example.org" }),
    );
    vi.mocked(listLists).mockResolvedValue([]);
    vi.mocked(getAccountLists).mockResolvedValue([]);
    vi.mocked(createList).mockResolvedValue({
      id: "20",
      title: "Close friends",
      replies_policy: "followed",
    });
    vi.mocked(addListMembers).mockResolvedValue({});
    const wrapper = await openProfile("/@alice@example.org");
    await wrapper.get(".menu__trigger").trigger("click");
    await menuItems()
      .find((i) => i.text().includes("Add to list"))!
      .trigger("click");
    await flushPromises();

    const panel = [...document.querySelectorAll(".modal__panel")].at(-1)!;
    const input = panel.querySelector<HTMLInputElement>(
      ".profile__lists-new .field__input",
    )!;
    input.value = "Close friends";
    input.dispatchEvent(new Event("input"));
    await flushPromises();
    const submit = [
      ...panel.querySelectorAll<HTMLButtonElement>("button"),
    ].find((b) => b.textContent?.trim() === "Create list")!;
    submit.click();
    await flushPromises();

    expect(vi.mocked(createList)).toHaveBeenCalledWith({
      title: "Close friends",
    });
    expect(vi.mocked(addListMembers)).toHaveBeenCalledWith("20", ["1"]);
    const box = panel.querySelector<HTMLInputElement>(
      ".profile__list-row input[type='checkbox']",
    )!;
    expect(box.checked).toBe(true);
    expect(panel.textContent).toContain("Close friends");
  });

  it("badges a local staff account as Admin/Mod", async () => {
    vi.mocked(lookup).mockResolvedValue(
      account({ yonder: { role: "admin" } } as Partial<Account>),
    );
    const wrapper = await openProfile("/@alice");
    const badges = wrapper.findAll(".profile__badge");
    expect(badges.some((b) => b.text() === "Admin")).toBe(true);

    vi.mocked(lookup).mockResolvedValue(
      account({ yonder: { role: "moderator" } } as Partial<Account>),
    );
    const wrapper2 = await openProfile("/@alice");
    expect(
      wrapper2.findAll(".profile__badge").some((b) => b.text() === "Mod"),
    ).toBe(true);
  });

  it("badges limited and suspended accounts, grayscale on suspended", async () => {
    vi.mocked(lookup).mockResolvedValue(account({ limited: true }));
    const wrapper = await openProfile("/@alice");
    expect(
      wrapper.findAll(".profile__badge").some((b) => b.text() === "Limited"),
    ).toBe(true);
    expect(wrapper.find(".actor-hero__media--grayscale").exists()).toBe(false);

    vi.mocked(lookup).mockResolvedValue(account({ suspended: true }));
    const wrapper2 = await openProfile("/@alice");
    expect(
      wrapper2.findAll(".profile__badge").some((b) => b.text() === "Suspended"),
    ).toBe(true);
    expect(wrapper2.find(".actor-hero__media--grayscale").exists()).toBe(true);
  });

  it("badges blocked and muted accounts, grayscale on blocked", async () => {
    const auth = useAuthStore();
    auth.setToken("tk");
    auth.account = { id: "42" } as never;
    vi.mocked(lookup).mockResolvedValue(
      account({ id: "1", acct: "alice@example.org" }),
    );
    vi.mocked(getRelationships).mockResolvedValue([
      {
        id: "1",
        following: false,
        followed_by: false,
        blocking: true,
        muting: true,
        note: "",
      } as never,
    ]);
    const wrapper = await openProfile("/@alice@example.org");
    const badges = wrapper.findAll(".profile__badge");
    expect(badges.some((b) => b.text() === "Blocked")).toBe(true);
    expect(badges.some((b) => b.text() === "Muted")).toBe(true);
    expect(wrapper.find(".actor-hero__media--grayscale").exists()).toBe(true);
  });

  it("offers 'Unlimit account' on a limited account and reverses", async () => {
    const auth = useAuthStore();
    auth.setToken("tk");
    auth.account = { id: "42" } as never;
    auth.role = "moderator";
    vi.mocked(lookup).mockResolvedValue(
      account({ id: "1", acct: "alice", limited: true }),
    );
    vi.mocked(getAccount).mockResolvedValue(
      account({ id: "1", acct: "alice", limited: false }),
    );
    vi.mocked(reverseAdminAction).mockResolvedValue({} as never);
    const wrapper = await openProfile("/@alice");
    await wrapper.get(".menu__trigger").trigger("click");
    const items = menuItems();
    const unlimit = items.find((i) => i.text() === "Unlimit account");
    expect(unlimit).toBeTruthy();
    expect(items.some((i) => i.text() === "Limit account")).toBe(false);
    await unlimit!.trigger("click");
    // Destructive actions confirm first.
    const modal = document.querySelector(".modal__body .btn--danger");
    expect(modal).toBeTruthy();
    await (modal as HTMLElement).click();
    await flushPromises();
    expect(reverseAdminAction).toHaveBeenCalledWith("1", "unsilence");
    expect(adminAccountAction).not.toHaveBeenCalled();
    expect(getAccount).toHaveBeenCalledWith("1");
  });

  it("hides a limited profile's timeline behind a notice for strangers", async () => {
    const auth = useAuthStore();
    auth.setToken("tk");
    auth.account = { id: "42" } as never;
    vi.mocked(lookup).mockResolvedValue(
      account({ id: "1", acct: "alice", limited: true }),
    );
    vi.mocked(getRelationships).mockResolvedValue([
      {
        id: "1",
        following: false,
        followed_by: false,
        blocking: false,
        muting: false,
        note: "",
      } as never,
    ]);
    const wrapper = await openProfile("/@alice");
    const notice = wrapper.find(".profile__limited");
    expect(notice.exists()).toBe(true);
    expect(notice.text()).toContain("limited on this instance");
    // Posts are not fetched until the viewer opts in.
    expect(accountStatuses).not.toHaveBeenCalled();
    await notice.get("button").trigger("click");
    await flushPromises();
    expect(accountStatuses).toHaveBeenCalled();
    expect(wrapper.find(".profile__limited").exists()).toBe(false);
    expect(wrapper.find(".timeline").exists()).toBe(true);
  });

  it("shows a limited profile's timeline to its followers directly", async () => {
    const auth = useAuthStore();
    auth.setToken("tk");
    auth.account = { id: "42" } as never;
    vi.mocked(lookup).mockResolvedValue(
      account({ id: "1", acct: "alice", limited: true }),
    );
    vi.mocked(getRelationships).mockResolvedValue([
      {
        id: "1",
        following: true,
        followed_by: false,
        blocking: false,
        muting: false,
        note: "",
      } as never,
    ]);
    const wrapper = await openProfile("/@alice");
    expect(wrapper.find(".profile__limited").exists()).toBe(false);
    expect(accountStatuses).toHaveBeenCalled();
  });

  it("shows a limited profile's timeline to the owner directly", async () => {
    const auth = useAuthStore();
    auth.setToken("tk");
    auth.account = { id: "1" } as never;
    vi.mocked(lookup).mockResolvedValue(
      account({ id: "1", acct: "alice", limited: true }),
    );
    const wrapper = await openProfile("/@alice");
    expect(wrapper.find(".profile__limited").exists()).toBe(false);
    expect(accountStatuses).toHaveBeenCalled();
  });

  it("offers 'Unsuspend account' on a suspended account and reverses", async () => {
    const auth = useAuthStore();
    auth.setToken("tk");
    auth.account = { id: "42" } as never;
    auth.role = "admin";
    vi.mocked(lookup).mockResolvedValue(
      account({ id: "1", acct: "alice", suspended: true }),
    );
    vi.mocked(getAccount).mockResolvedValue(
      account({ id: "1", acct: "alice", suspended: false }),
    );
    vi.mocked(reverseAdminAction).mockResolvedValue({} as never);
    const wrapper = await openProfile("/@alice");
    await wrapper.get(".menu__trigger").trigger("click");
    const unsuspend = menuItems().find((i) => i.text() === "Unsuspend account");
    expect(unsuspend).toBeTruthy();
    await unsuspend!.trigger("click");
    const modal = document.querySelector(".modal__body .btn--danger");
    expect(modal).toBeTruthy();
    await (modal as HTMLElement).click();
    await flushPromises();
    expect(reverseAdminAction).toHaveBeenCalledWith("1", "unsuspend");
  });

  it("offers 'Sync posts' for remote accounts and reloads the timeline", async () => {
    const auth = useAuthStore();
    auth.setToken("tk");
    auth.account = { id: "42" } as never;
    vi.mocked(lookup).mockResolvedValue(
      account({ id: "7", acct: "alice@example.org" }),
    );
    const wrapper = await openProfile("/@alice@example.org");
    await wrapper.get(".menu__trigger").trigger("click");
    const item = lastMenuItems().find((i) =>
      i.text().includes("Sync posts from example.org"),
    );
    expect(item).toBeDefined();
    const statusCalls = vi.mocked(accountStatuses).mock.calls.length;
    await item!.trigger("click");
    await flushPromises();
    expect(syncRemoteAccount).toHaveBeenCalledWith("7");
    // Imported posts surface without a manual reload.
    expect(vi.mocked(accountStatuses).mock.calls.length).toBeGreaterThan(
      statusCalls,
    );
  });

  it("loads the next timeline page when the sentinel enters view", async () => {
    vi.mocked(lookup).mockResolvedValue(account({}));
    vi.mocked(accountStatuses).mockImplementation((_id, q) => {
      if (q?.pinned) return Promise.resolve({ items: [] });
      if (q?.max_id === "10")
        return Promise.resolve({ items: [status({ id: "11" })] });
      return Promise.resolve({
        items: [status({ id: "10" })],
        next: "https://i.example/api/v1/accounts/1/statuses?max_id=10",
      });
    });
    const wrapper = await openProfile("/@alice");
    expect(wrapper.findAll(".status-card")).toHaveLength(1);
    FakeObserver.last.intersect();
    await flushPromises();
    expect(
      vi.mocked(accountStatuses).mock.calls.some(([, q]) => q?.max_id === "10"),
    ).toBe(true);
    expect(wrapper.findAll(".status-card")).toHaveLength(2);
  });

  it("hides 'Sync posts' for local accounts", async () => {
    const auth = useAuthStore();
    auth.setToken("tk");
    auth.account = { id: "42" } as never;
    vi.mocked(lookup).mockResolvedValue(account({ acct: "alice" }));
    const wrapper = await openProfile("/@alice");
    await wrapper.get(".menu__trigger").trigger("click");
    expect(lastMenuItems().some((i) => i.text().includes("Sync posts"))).toBe(
      false,
    );
  });

  it("opens the banner in the media viewer on click", async () => {
    vi.mocked(lookup).mockResolvedValue(
      account({
        header: "https://example.org/banner.png",
        avatar: "https://example.org/avatar.png",
      }),
    );
    const wrapper = await openProfile("/@alice");
    await wrapper.get(".actor-hero__banner-btn").trigger("click");
    await flushPromises();
    const img = document.querySelector<HTMLImageElement>(
      "[data-testid='media-modal'] .media-modal__img",
    );
    expect(img?.src).toBe("https://example.org/banner.png");
    wrapper.unmount();
    expect(document.querySelector("[data-testid='media-modal']")).toBeNull();
  });

  it("opens the avatar in the media viewer on click", async () => {
    vi.mocked(lookup).mockResolvedValue(
      account({
        header: "https://example.org/banner.png",
        avatar: "https://example.org/avatar.png",
      }),
    );
    const wrapper = await openProfile("/@alice");
    await wrapper.get(".actor-hero__avatar-btn").trigger("click");
    await flushPromises();
    const img = document.querySelector<HTMLImageElement>(
      "[data-testid='media-modal'] .media-modal__img",
    );
    expect(img?.src).toBe("https://example.org/avatar.png");
    wrapper.unmount();
    expect(document.querySelector("[data-testid='media-modal']")).toBeNull();
  });

  it("navigates between banner and avatar inside the viewer", async () => {
    vi.mocked(lookup).mockResolvedValue(
      account({
        header: "https://example.org/banner.png",
        avatar: "https://example.org/avatar.png",
      }),
    );
    const wrapper = await openProfile("/@alice");
    await wrapper.get(".actor-hero__banner-btn").trigger("click");
    await flushPromises();
    const img = () =>
      document.querySelector<HTMLImageElement>(
        "[data-testid='media-modal'] .media-modal__img",
      );
    expect(img()?.src).toBe("https://example.org/banner.png");
    document.querySelector<HTMLElement>("[data-testid='media-next']")!.click();
    await flushPromises();
    expect(img()?.src).toBe("https://example.org/avatar.png");
    wrapper.unmount();
  });

  it("renders no image buttons when the account has no media", async () => {
    vi.mocked(lookup).mockResolvedValue(account({}));
    const wrapper = await openProfile("/@alice");
    expect(wrapper.find(".actor-hero__banner-btn").exists()).toBe(false);
    expect(wrapper.find(".actor-hero__avatar-btn").exists()).toBe(false);
    expect(wrapper.find(".actor-hero__avatar").exists()).toBe(true);
  });

  describe("Events tab", () => {
    function setEventsEnabled(enabled: boolean) {
      useInstanceStore().entity = {
        yonder: { events_enabled: enabled },
      } as never;
    }

    const tabLabels = (wrapper: ReturnType<typeof mountWith>["wrapper"]) =>
      wrapper.findAll(".tabs button").map((b) => b.text());

    async function openEventsTab(
      wrapper: ReturnType<typeof mountWith>["wrapper"],
    ) {
      const tab = wrapper
        .findAll(".tabs button")
        .find((b) => b.text() === "Events");
      expect(tab, "Events tab").toBeTruthy();
      await tab!.trigger("click");
      await flushPromises();
    }

    it("hides the tab when the instance disables events", async () => {
      setEventsEnabled(false);
      vi.mocked(lookup).mockResolvedValue(account({ acct: "alice" }));
      const wrapper = await openProfile("/@alice");
      expect(tabLabels(wrapper)).toEqual(["Posts", "Media"]);
      expect(listEventsMock).not.toHaveBeenCalled();
    });

    it("lists the account's events through the list API", async () => {
      setEventsEnabled(true);
      vi.mocked(lookup).mockResolvedValue(account({ id: "1", acct: "alice" }));
      listEventsMock.mockResolvedValue({
        items: [status({ id: "ev-1", content: "<p>meetup</p>" })],
        next: undefined,
      });
      const wrapper = await openProfile("/@alice");
      await openEventsTab(wrapper);
      expect(listEventsMock).toHaveBeenCalledWith({
        scope: "account:1",
        limit: 20,
        cursor: undefined,
        include_cancelled: true,
      });
      expect(wrapper.text()).toContain("meetup");
    });

    it("shows the empty state when the account has no events", async () => {
      setEventsEnabled(true);
      vi.mocked(lookup).mockResolvedValue(account({ acct: "alice" }));
      const wrapper = await openProfile("/@alice");
      await openEventsTab(wrapper);
      expect(wrapper.text()).toContain("No events.");
    });

    it("surfaces a failed events load as an alert", async () => {
      setEventsEnabled(true);
      vi.mocked(lookup).mockResolvedValue(account({ acct: "alice" }));
      listEventsMock.mockRejectedValue(new Error("boom"));
      const wrapper = await openProfile("/@alice");
      await openEventsTab(wrapper);
      expect(wrapper.find("[role='alert']").text()).toContain(
        "Something went wrong.",
      );
    });

    it("ignores an events response that lands after the account changed", async () => {
      setEventsEnabled(true);
      let resolveAlice!: (v: unknown) => void;
      listEventsMock.mockImplementation(({ scope }: { scope: string }) =>
        scope === "account:1"
          ? new Promise((r) => (resolveAlice = r))
          : Promise.resolve({
              items: [status({ id: "bob-ev", content: "<p>bob event</p>" })],
              next: undefined,
            }),
      );
      vi.mocked(lookup).mockImplementation((acct: string) =>
        Promise.resolve(
          acct.includes("bob")
            ? account({ id: "2", acct: "bob" })
            : account({ id: "1", acct: "alice" }),
        ),
      );
      const { wrapper, router } = mountWith(ProfilePage);
      await router.push("/@alice");
      await flushPromises();
      await openEventsTab(wrapper);
      // Navigate away while alice's events request is still in flight.
      await router.push("/@bob");
      await flushPromises();
      expect(wrapper.text()).toContain("bob event");
      resolveAlice({
        items: [status({ id: "alice-ev", content: "<p>alice event</p>" })],
        next: undefined,
      });
      await flushPromises();
      expect(wrapper.text()).toContain("bob event");
      expect(wrapper.text()).not.toContain("alice event");
    });

    it("reloads posts, not events, when leaving the Events tab", async () => {
      setEventsEnabled(true);
      vi.mocked(lookup).mockResolvedValue(account({ acct: "alice" }));
      const wrapper = await openProfile("/@alice");
      await openEventsTab(wrapper);
      const eventsCalls = listEventsMock.mock.calls.length;
      const postCalls = vi.mocked(accountStatuses).mock.calls.length;
      await wrapper.findAll(".tabs button")[0].trigger("click");
      await flushPromises();
      expect(vi.mocked(accountStatuses).mock.calls.length).toBeGreaterThan(
        postCalls,
      );
      expect(listEventsMock.mock.calls.length).toBe(eventsCalls);
    });

    it("does not start a duplicate first page while one is in flight", async () => {
      setEventsEnabled(true);
      vi.mocked(lookup).mockResolvedValue(account({ acct: "alice" }));
      let resolveFirst!: (v: unknown) => void;
      listEventsMock.mockImplementationOnce(
        () => new Promise((r) => (resolveFirst = r)),
      );
      const wrapper = await openProfile("/@alice");
      await openEventsTab(wrapper);
      await wrapper.findAll(".tabs button")[0].trigger("click");
      await openEventsTab(wrapper);
      expect(listEventsMock).toHaveBeenCalledTimes(1);
      resolveFirst({
        items: [status({ id: "ev-once", content: "<p>once</p>" })],
        next: undefined,
      });
      await flushPromises();
      expect(wrapper.text()).toContain("once");
    });
  });

  describe("Collections tab", () => {
    function setCollectionsEnabled(enabled: boolean) {
      useInstanceStore().entity = {
        yonder: { collections_enabled: enabled, events_enabled: false },
      } as never;
    }

    const tabLabels = (wrapper: ReturnType<typeof mountWith>["wrapper"]) =>
      wrapper.findAll(".tabs button").map((b) => b.text());

    it("is hidden when the instance feature flag is off", async () => {
      setCollectionsEnabled(false);
      vi.mocked(accountCollections).mockResolvedValue([collection()]);
      vi.mocked(lookup).mockResolvedValue(account({ acct: "alice" }));
      const wrapper = await openProfile("/@alice");
      await flushPromises();
      expect(tabLabels(wrapper)).toEqual(["Posts", "Media"]);
      expect(accountCollections).not.toHaveBeenCalled();
    });

    it("is hidden when the account has no viewer-visible collections", async () => {
      setCollectionsEnabled(true);
      vi.mocked(lookup).mockResolvedValue(account({ acct: "alice" }));
      const wrapper = await openProfile("/@alice");
      await flushPromises();
      expect(accountCollections).toHaveBeenCalledWith("1");
      expect(tabLabels(wrapper)).toEqual(["Posts", "Media"]);
    });

    it("appears and renders collection cards when at least one is visible", async () => {
      setCollectionsEnabled(true);
      vi.mocked(accountCollections).mockResolvedValue([collection()]);
      vi.mocked(lookup).mockResolvedValue(account({ id: "1", acct: "alice" }));
      const wrapper = await openProfile("/@alice");
      await flushPromises();
      expect(tabLabels(wrapper)).toContain("Collections");
      const tab = wrapper
        .findAll(".tabs button")
        .find((b) => b.text() === "Collections")!;
      await tab.trigger("click");
      await flushPromises();
      const card = wrapper.find("[data-testid='profile-collection-card']");
      expect(card.exists()).toBe(true);
      expect(card.text()).toContain("Recipes");
      expect(card.text()).toContain("Public");
    });

    it("links remote collection cards to their detail page", async () => {
      setCollectionsEnabled(true);
      vi.mocked(accountCollections).mockResolvedValue([
        collection({
          id: "remote:99",
          title: "Remote picks",
          source: "pixelfed.example",
        }),
      ]);
      vi.mocked(lookup).mockResolvedValue(account({ id: "1", acct: "alice" }));
      const wrapper = await openProfile("/@alice");
      await flushPromises();
      const tab = wrapper
        .findAll(".tabs button")
        .find((b) => b.text() === "Collections")!;
      await tab.trigger("click");
      await flushPromises();
      const link = wrapper.find(
        "[data-testid='profile-collection-card'] a.profile__collection-title",
      );
      expect(link.exists()).toBe(true);
      expect(link.attributes("href")).toBe("/collections/remote%3A99");
    });
  });
});

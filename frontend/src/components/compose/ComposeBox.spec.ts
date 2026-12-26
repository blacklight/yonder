import { describe, expect, it, vi, beforeEach } from "vitest";
import { flushPromises, mount } from "@vue/test-utils";
import { createMemoryHistory, createRouter } from "vue-router";
import { i18n } from "@/i18n";
import { mountWith } from "@/test/render";
import { useAuthStore } from "@/stores/auth";
import { useComposeStore } from "@/stores/compose";
import { useSettingsStore } from "@/stores/settings";
import { useToastsStore } from "@/stores/toasts";
import ComposeBox from "./ComposeBox.vue";
import { getInstance } from "@/api/instance";

vi.mock("@/api/emojis", () => ({
  customEmojis: vi.fn().mockResolvedValue([
    {
      shortcode: "blob",
      url: "https://example.com/blob.png",
      visible_in_picker: true,
    },
    { shortcode: "hidden", url: "/h.png", visible_in_picker: false },
  ]),
}));
vi.mock("@/api/instance", () => ({
  getInstance: vi.fn().mockResolvedValue({
    configuration: {
      statuses: { max_characters: 500, max_media_attachments: 4 },
      polls: { max_options: 4, min_expiration: 300, max_expiration: 2629746 },
    },
  }),
  composeLimits: vi.fn().mockReturnValue({
    maxCharacters: 500,
    maxMediaAttachments: 4,
    poll: {
      maxOptions: 4,
      maxCharactersPerOption: 80,
      minExpiration: 300,
      maxExpiration: 2629746,
    },
  }),
}));

function mockPost(body: unknown = { id: "1" }) {
  return vi
    .spyOn(globalThis, "fetch")
    .mockImplementation(() =>
      Promise.resolve(new Response(JSON.stringify(body), { status: 200 })),
    );
}

const ACCOUNTS = [
  {
    id: "a1",
    username: "alice",
    acct: "alice",
    display_name: "Alice A",
    avatar: "/a1.png",
  },
  {
    id: "a2",
    username: "alina",
    acct: "alina@remote.example",
    display_name: "",
    avatar: "/a2.png",
  },
];

/** fetch mock that answers the search endpoint and 404s the rest. */
function mockSearch(accounts = ACCOUNTS, hashtags: { name: string }[] = []) {
  return vi.spyOn(globalThis, "fetch").mockImplementation((input) => {
    const isSearch = String(input).includes("/api/v2/search");
    return Promise.resolve(
      new Response(
        JSON.stringify(
          isSearch
            ? { accounts, statuses: [], hashtags }
            : { error: "not found" },
        ),
        { status: isSearch ? 200 : 404 },
      ),
    );
  });
}

/** Debounce window in `updateAutocomplete` is 200 ms. */
const waitSuggest = () => new Promise((r) => setTimeout(r, 300));

describe("ComposeBox", () => {
  beforeEach(() => {
    vi.restoreAllMocks();
    localStorage.clear();
    useAuthStore().setToken("t");
    useComposeStore().reset();
    useToastsStore().items = [];
  });

  it("posts with Idempotency-Key and resets", async () => {
    const spy = mockPost();
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    await wrapper.get("[data-testid='compose-text']").setValue("hello world");
    await wrapper.get("[data-testid='post']").trigger("click");
    await flushPromises();
    const [, init] = spy.mock.calls[0];
    expect((init!.headers as Headers).get("Idempotency-Key")).toBeTruthy();
    expect(JSON.parse(init!.body as string).status).toBe("hello world");
    expect(useComposeStore().draft.text).toBe("");
  });

  it("shows an Open toast linking to the new post", async () => {
    mockPost({ id: "42" });
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    await wrapper.get("[data-testid='compose-text']").setValue("hello world");
    await wrapper.get("[data-testid='post']").trigger("click");
    await flushPromises();
    expect(useToastsStore().items).toHaveLength(1);
    expect(useToastsStore().items[0]).toMatchObject({
      text: "Posted",
      kind: "success",
      action: "Open",
      to: "/statuses/42",
    });
  });

  it("scheduled posts get no Open toast", async () => {
    mockPost({ id: "s1", scheduled_at: "2030-01-01T00:00:00.000Z" });
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    await wrapper.get("[data-testid='compose-text']").setValue("later");
    useComposeStore().update({ scheduledAt: "2030-01-01T00:00:00.000Z" });
    await wrapper.get("[data-testid='post']").trigger("click");
    await flushPromises();
    expect(useToastsStore().items).toHaveLength(0);
  });

  it("editing a post shows an Open toast linking to it", async () => {
    const status = {
      id: "7",
      content: "<p>edited body</p>",
      media_attachments: [],
      spoiler_text: "",
      sensitive: false,
      language: "en",
      visibility: "public",
      tags: [],
    };
    const spy = vi
      .spyOn(globalThis, "fetch")
      .mockImplementation(() =>
        Promise.resolve(new Response(JSON.stringify(status), { status: 200 })),
      );
    // `?edit=<id>` is read from the route on mount, so navigate before
    // mounting rather than going through mountWith's default "/".
    const router = createRouter({
      history: createMemoryHistory(),
      routes: [{ path: "/compose", component: ComposeBox }],
    });
    await router.push("/compose?edit=7");
    await router.isReady();
    const wrapper = mount(ComposeBox, {
      global: { plugins: [i18n, router] },
    });
    await flushPromises();
    await wrapper.get("[data-testid='post']").trigger("click");
    await flushPromises();
    expect(
      spy.mock.calls.some(
        ([, i]) => (i as RequestInit | undefined)?.method === "PUT",
      ),
    ).toBe(true);
    expect(useToastsStore().items).toHaveLength(1);
    expect(useToastsStore().items[0]).toMatchObject({
      text: "Updated",
      kind: "success",
      action: "Open",
      to: "/statuses/7",
    });
  });

  it("editing a group Page keeps note type and submits its thread title", async () => {
    const status = {
      id: "9",
      content: "<p>group body</p>",
      media_attachments: [],
      spoiler_text: "",
      sensitive: false,
      language: "en",
      visibility: "public",
      in_reply_to_id: null,
      tags: [],
      yonder: {
        source: "group body",
        content_type: "text/markdown",
        article: { title: "Thread title", summary: null, cover: null },
        group: {
          id: "20",
          acct: "rust@x.test",
          display_name: "Rust",
          url: "https://x.test/c/rust",
          is_local: false,
        },
      },
    };
    const spy = vi
      .spyOn(globalThis, "fetch")
      .mockImplementation(() =>
        Promise.resolve(new Response(JSON.stringify(status), { status: 200 })),
      );
    const router = createRouter({
      history: createMemoryHistory(),
      routes: [{ path: "/compose", component: ComposeBox }],
    });
    await router.push("/compose?edit=9");
    await router.isReady();
    const wrapper = mount(ComposeBox, {
      global: { plugins: [i18n, router] },
    });
    await flushPromises();

    const draft = useComposeStore().draft;
    expect(draft.postType).toBe("note");
    expect(draft.groupId).toBe("20");
    expect(draft.groupAcct).toBe("rust@x.test");
    expect(draft.title).toBe("Thread title");
    expect(wrapper.get("[data-testid='thread-title']").element).toHaveProperty(
      "value",
      "Thread title",
    );
    expect(wrapper.find("[data-testid='article-title']").exists()).toBe(false);
    expect(
      wrapper.get("[data-testid='channel-picker']").attributes("disabled"),
    ).toBeDefined();
    expect(
      wrapper
        .get("[data-testid='channel-chip']")
        .find("[aria-label='Remove channel']")
        .exists(),
    ).toBe(false);

    await wrapper.get("[data-testid='thread-title']").setValue("Edited title");
    await wrapper.get("[data-testid='post']").trigger("click");
    await flushPromises();
    const put = spy.mock.calls.find(
      ([, i]) => (i as RequestInit | undefined)?.method === "PUT",
    );
    expect(put).toBeTruthy();
    const body = JSON.parse((put![1] as RequestInit).body as string);
    expect(body.post_type).toBe("note");
    expect(body.title).toBe("Edited title");
    expect(body.summary).toBeUndefined();
    expect(body.cover_media_id).toBeUndefined();
  });

  it("editing a non-direct event drops a stale invitee list", async () => {
    // Invitees are direct-only; a wider-visibility event can carry a
    // stale stored list (pre-guard data). The edit must send
    // `invitees: []` — hydrating the ids would 422 every save.
    const status = {
      id: "7",
      content: "<p>event body</p>",
      media_attachments: [],
      spoiler_text: "",
      sensitive: false,
      language: "en",
      visibility: "public",
      tags: [],
      yonder: {
        event: {
          name: "Gig night",
          status: "scheduled",
          start_time: "2030-06-01T18:00:00+00:00",
          timezone: "UTC",
          invitees: ["999"],
          locations: [],
        },
      },
    };
    const spy = vi
      .spyOn(globalThis, "fetch")
      .mockImplementation(() =>
        Promise.resolve(new Response(JSON.stringify(status), { status: 200 })),
      );
    const router = createRouter({
      history: createMemoryHistory(),
      routes: [{ path: "/compose", component: ComposeBox }],
    });
    await router.push("/compose?edit=7");
    await router.isReady();
    const wrapper = mount(ComposeBox, {
      global: { plugins: [i18n, router] },
    });
    await flushPromises();
    await wrapper.get("[data-testid='post']").trigger("click");
    await flushPromises();
    const put = spy.mock.calls.find(
      ([, i]) => (i as RequestInit | undefined)?.method === "PUT",
    );
    expect(put).toBeTruthy();
    const body = JSON.parse((put![1] as RequestInit).body as string);
    expect(body.event.invitees).toEqual([]);
  });

  it("editing a direct event preserves its invitee list", async () => {
    const status = {
      id: "8",
      content: "<p>event body</p>",
      media_attachments: [],
      spoiler_text: "",
      sensitive: false,
      language: "en",
      visibility: "direct",
      tags: [],
      yonder: {
        event: {
          name: "Secret gig",
          status: "scheduled",
          start_time: "2030-06-01T18:00:00+00:00",
          timezone: "UTC",
          invitees: ["999"],
          locations: [],
        },
      },
    };
    const spy = vi
      .spyOn(globalThis, "fetch")
      .mockImplementation(() =>
        Promise.resolve(new Response(JSON.stringify(status), { status: 200 })),
      );
    const router = createRouter({
      history: createMemoryHistory(),
      routes: [{ path: "/compose", component: ComposeBox }],
    });
    await router.push("/compose?edit=8");
    await router.isReady();
    const wrapper = mount(ComposeBox, {
      global: { plugins: [i18n, router] },
    });
    await flushPromises();
    await wrapper.get("[data-testid='post']").trigger("click");
    await flushPromises();
    const put = spy.mock.calls.find(
      ([, i]) => (i as RequestInit | undefined)?.method === "PUT",
    );
    expect(put).toBeTruthy();
    const body = JSON.parse((put![1] as RequestInit).body as string);
    expect(body.event.invitees).toEqual(["999"]);
  });

  it("Ctrl+Enter submits from the textarea, plain Enter does not", async () => {
    const spy = mockPost();
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    const text = wrapper.get("[data-testid='compose-text']");
    await text.setValue("hello world");
    await text.trigger("keydown", { key: "Enter" });
    await flushPromises();
    expect(spy).not.toHaveBeenCalled();
    await text.trigger("keydown", { key: "Enter", ctrlKey: true });
    await flushPromises();
    const body = JSON.parse(spy.mock.calls[0][1]!.body as string);
    expect(body.status).toBe("hello world");
  });

  it("Cmd+Enter (macOS) also submits", async () => {
    const spy = mockPost();
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    const text = wrapper.get("[data-testid='compose-text']");
    await text.setValue("meta submit");
    await text.trigger("keydown", { key: "Enter", metaKey: true });
    await flushPromises();
    expect(spy).toHaveBeenCalled();
  });

  it("Ctrl+Enter does not bypass posting limits", async () => {
    const spy = mockPost();
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    const text = wrapper.get("[data-testid='compose-text']");
    await text.setValue("x".repeat(501));
    await text.trigger("keydown", { key: "Enter", ctrlKey: true });
    await flushPromises();
    expect(spy).not.toHaveBeenCalled();
  });

  it("disables post over the character limit", async () => {
    mockPost();
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    await wrapper.get("[data-testid='compose-text']").setValue("x".repeat(501));
    expect(wrapper.get("[data-testid='counter']").text()).toContain(
      "501 / 500",
    );
    expect(
      wrapper.get("[data-testid='post']").attributes("disabled"),
    ).toBeDefined();
  });

  it("reply context sets in_reply_to_id without manual mentions", async () => {
    const spy = mockPost();
    const compose = useComposeStore();
    compose.openReply({
      id: "42",
      account: { acct: "bob" },
      reblog: null,
    } as never);
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    await wrapper.get("[data-testid='post']").trigger("click");
    await flushPromises();
    const body = JSON.parse(spy.mock.calls[0][1]!.body as string);
    expect(body.in_reply_to_id).toBe("42");
    expect(body.status).toBe("@bob ");
  });

  it("a reply to a CW'd post inherits the warning", async () => {
    const spy = mockPost();
    const compose = useComposeStore();
    compose.openReply({
      id: "42",
      account: { acct: "bob" },
      spoiler_text: "nsfw",
    } as never);
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    await wrapper.get("[data-testid='post']").trigger("click");
    await flushPromises();
    const body = JSON.parse(spy.mock.calls[0][1]!.body as string);
    expect(body.spoiler_text).toBe("nsfw");
    expect(body.sensitive).toBe(true);
  });

  it("scheduled posts carry scheduled_at", async () => {
    const spy = mockPost();
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    await wrapper.get("[data-testid='compose-text']").setValue("later");
    useComposeStore().update({ scheduledAt: "2030-01-01T00:00:00.000Z" });
    await wrapper.get("[data-testid='post']").trigger("click");
    await flushPromises();
    const body = JSON.parse(spy.mock.calls[0][1]!.body as string);
    expect(body.scheduled_at).toBe("2030-01-01T00:00:00.000Z");
  });

  it("reuses the idempotency key for an unchanged retry, mints a new one on edit", async () => {
    vi.spyOn(globalThis, "fetch").mockImplementation(() =>
      Promise.resolve(
        new Response(JSON.stringify({ error: "boom" }), { status: 500 }),
      ),
    );
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    await wrapper.get("[data-testid='compose-text']").setValue("first");
    const post = () => wrapper.get("[data-testid='post']").trigger("click");

    await post();
    await flushPromises();
    const key1 = (vi.mocked(fetch).mock.calls[0][1]!.headers as Headers).get(
      "Idempotency-Key",
    );
    // Same body → same key (replay is safe server-side).
    await post();
    await flushPromises();
    const key2 = (vi.mocked(fetch).mock.calls[1][1]!.headers as Headers).get(
      "Idempotency-Key",
    );
    expect(key2).toBe(key1);
    // Edited body → a new key so a committed-but-timed-out first post
    // can't silently swallow the change.
    await wrapper.get("[data-testid='compose-text']").setValue("changed");
    await post();
    await flushPromises();
    const key3 = (vi.mocked(fetch).mock.calls[2][1]!.headers as Headers).get(
      "Idempotency-Key",
    );
    expect(key3).not.toBe(key1);
  });

  it("a poll with fewer than two options cannot be posted", async () => {
    mockPost();
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    await wrapper.get("[data-testid='compose-text']").setValue("poll time");
    await wrapper.get("[data-testid='poll-toggle']").trigger("click");
    // Two blank options → post stays disabled.
    expect(
      wrapper.get("[data-testid='post']").attributes("disabled"),
    ).toBeDefined();
    const inputs = wrapper.findAll(".poll__option");
    await inputs[0].setValue("yes");
    await inputs[1].setValue("no");
    expect(
      wrapper.get("[data-testid='post']").attributes("disabled"),
    ).toBeUndefined();
  });

  it("media and poll are mutually exclusive", async () => {
    mockPost({ id: "m1", url: "/m/1", preview_url: "/m/1", type: "image" });
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    // Open the poll builder.
    await wrapper.get("[data-testid='poll-toggle']").trigger("click");
    expect(useComposeStore().draft.poll).toBeTruthy();
    // Selecting media clears the poll (and poll button disables with media).
    const input = wrapper.get("[data-testid='media-input']");
    Object.defineProperty(input.element, "files", {
      value: [new File(["x"], "a.png", { type: "image/png" })],
    });
    await input.trigger("change");
    await flushPromises();
    expect(useComposeStore().draft.poll).toBeNull();
    expect(useComposeStore().draft.mediaIds).toContain("m1");
  });

  async function seedMedia(wrapper: {
    get: (s: string) => {
      element: HTMLInputElement;
      trigger: (e: string) => Promise<void>;
    };
  }) {
    const input = wrapper.get("[data-testid='media-input']");
    Object.defineProperty(input.element, "files", {
      value: [new File(["x"], "a.png", { type: "image/png" })],
    });
    await input.trigger("change");
    await flushPromises();
  }

  it("ALT badge opens a modal that saves the description", async () => {
    const spy = mockPost({
      id: "m1",
      url: "/m/1",
      preview_url: "/m/1",
      type: "image",
    });
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    await seedMedia(wrapper);

    await wrapper.get("[data-testid='alt-edit']").trigger("click");
    await flushPromises();
    const ta = document.body.querySelector<HTMLTextAreaElement>(
      "[data-testid='alt-text']",
    );
    expect(ta).toBeTruthy();
    ta!.value = "a cat on a keyboard";
    ta!.dispatchEvent(new Event("input"));
    document.querySelector<HTMLElement>("[data-testid='alt-save']")!.click();
    await flushPromises();

    const put = spy.mock.calls.find(
      ([u, i]) =>
        String(u).includes("/api/v1/media/m1") &&
        (i as RequestInit)?.method === "PUT",
    );
    expect(put).toBeTruthy();
    expect(JSON.parse(put![1]!.body as string).description).toBe(
      "a cat on a keyboard",
    );
    // The modal closed and the badge shows the description is set.
    expect(document.body.querySelector(".modal__panel")).toBeFalsy();
  });

  it("closing the alt modal without saving sends no update", async () => {
    const spy = mockPost({
      id: "m1",
      url: "/m/1",
      preview_url: "/m/1",
      type: "image",
    });
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    await seedMedia(wrapper);

    await wrapper.get("[data-testid='alt-edit']").trigger("click");
    await flushPromises();
    const ta = document.body.querySelector<HTMLTextAreaElement>(
      "[data-testid='alt-text']",
    );
    ta!.value = "typed but discarded";
    ta!.dispatchEvent(new Event("input"));
    document.querySelector<HTMLElement>(".modal__close")!.click();
    await flushPromises();

    expect(
      spy.mock.calls.some(
        ([u, i]) =>
          String(u).includes("/api/v1/media/m1") &&
          (i as RequestInit)?.method === "PUT",
      ),
    ).toBe(false);
    expect(document.body.querySelector(".modal__panel")).toBeFalsy();
  });

  it("schedule toggle reveals the picker and clears the time when toggled off", async () => {
    mockPost();
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    expect(wrapper.find(".compose__schedule").exists()).toBe(false);
    await wrapper.get("[data-testid='schedule-toggle']").trigger("click");
    expect(wrapper.find(".compose__schedule").exists()).toBe(true);
    // A set time keeps the row visible even without the toggle open.
    useComposeStore().update({ scheduledAt: "2030-01-01T00:00:00.000Z" });
    await flushPromises();
    await wrapper.get("[data-testid='schedule-toggle']").trigger("click");
    await flushPromises();
    expect(useComposeStore().draft.scheduledAt).toBeNull();
    expect(wrapper.find(".compose__schedule").exists()).toBe(false);
  });

  it("blocks posting a schedule time in the past", async () => {
    mockPost();
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    await wrapper.get("[data-testid='compose-text']").setValue("later");
    useComposeStore().update({ scheduledAt: "2000-01-01T00:00:00.000Z" });
    await flushPromises();
    expect(
      wrapper.get("[data-testid='post']").attributes("disabled"),
    ).toBeDefined();
    expect(wrapper.text()).toContain("future");
  });

  it("rehydrates persisted draft media ids on reload", async () => {
    const spy = vi.spyOn(globalThis, "fetch").mockImplementation((input) => {
      const url = String(input);
      const ok = url.includes("/api/v2/media/m9");
      return Promise.resolve(
        new Response(
          JSON.stringify(
            ok
              ? { id: "m9", url: "/m/9", preview_url: "/m/9", type: "image" }
              : { error: "not found" },
          ),
          { status: ok ? 200 : 404 },
        ),
      );
    });
    useComposeStore().update({ mediaIds: ["m9", "gone"] });
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    // The missing id drops out of the draft; the live one previews.
    const called = spy.mock.calls.map(([u]) => String(u));
    expect(called.some((u) => u.includes("/api/v2/media/m9"))).toBe(true);
    expect(called.some((u) => u.includes("/api/v2/media/gone"))).toBe(true);
    expect(wrapper.findAll(".compose__media-item")).toHaveLength(1);
    expect(useComposeStore().draft.mediaIds).toEqual(["m9"]);
  });

  it("@token shows matching accounts and a click inserts @acct", async () => {
    const spy = mockSearch();
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    await wrapper.get("[data-testid='compose-text']").setValue("hi @ali");
    await waitSuggest();
    await flushPromises();
    expect(String(spy.mock.calls.at(-1)![0])).toContain(
      "/api/v2/search?q=ali&type=accounts",
    );
    const items = wrapper.findAll(".text-ac__item");
    expect(items).toHaveLength(2);
    expect(items[0].text()).toContain("@alice");
    await items[0].trigger("mousedown");
    expect(useComposeStore().draft.text).toBe("hi @alice ");
    expect(wrapper.find("[data-testid='text-ac']").exists()).toBe(false);
  });

  it("arrow keys + Enter select a suggestion; plain Enter does not submit", async () => {
    const spy = mockSearch();
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    const text = wrapper.get("[data-testid='compose-text']");
    await text.setValue("@al");
    await waitSuggest();
    await flushPromises();
    await text.trigger("keydown", { key: "ArrowDown" });
    await text.trigger("keydown", { key: "Enter" });
    await flushPromises();
    expect(useComposeStore().draft.text).toBe("@alina@remote.example ");
    // The Enter above was consumed by the dropdown — no POST fired.
    expect(spy.mock.calls.every(([u]) => String(u).includes("/search"))).toBe(
      true,
    );
  });

  it("Escape dismisses the list until the token changes", async () => {
    mockSearch();
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    const text = wrapper.get("[data-testid='compose-text']");
    await text.setValue("@al");
    await waitSuggest();
    await flushPromises();
    expect(wrapper.find("[data-testid='text-ac']").exists()).toBe(true);
    await text.trigger("keydown", { key: "Escape" });
    await text.trigger("keyup", { key: "Escape" });
    expect(wrapper.find("[data-testid='text-ac']").exists()).toBe(false);
    // Editing the token re-arms suggestions.
    await text.setValue("@alin");
    await waitSuggest();
    await flushPromises();
    expect(wrapper.find("[data-testid='text-ac']").exists()).toBe(true);
  });

  it("no @-token means no suggestions", async () => {
    const spy = mockSearch();
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    await wrapper
      .get("[data-testid='compose-text']")
      .setValue("mail alice@example.com and @ alone");
    await waitSuggest();
    await flushPromises();
    // 'alice@example' mid-word is not a mention token (no boundary
    // before the '@'), and '@ alone' has the '@' separated from the
    // caret token by a space — nothing should fire a search.
    expect(
      spy.mock.calls.filter(([u]) => String(u).includes("/api/v2/search")),
    ).toHaveLength(0);
    expect(wrapper.find("[data-testid='text-ac']").exists()).toBe(false);
  });

  it("keeps draft media ids when rehydration fails transiently", async () => {
    vi.spyOn(globalThis, "fetch").mockImplementation((input) => {
      const url = String(input);
      const ok = url.includes("/api/v2/media/m9");
      return Promise.resolve(
        new Response(
          JSON.stringify(
            ok
              ? { id: "m9", url: "/m/9", preview_url: "/m/9", type: "image" }
              : { error: "upstream" },
          ),
          { status: ok ? 200 : 500 },
        ),
      );
    });
    useComposeStore().update({ mediaIds: ["m9", "flaky"] });
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    // A 500 is transient: the id stays as a placeholder tile instead
    // of being dropped from the persisted draft.
    expect(wrapper.findAll(".compose__media-item")).toHaveLength(2);
    expect(useComposeStore().draft.mediaIds).toEqual(["m9", "flaky"]);
  });

  it("direct prop hides the visibility picker and pins the wire value", async () => {
    const spy = mockPost();
    const { wrapper } = mountWith(ComposeBox, { props: { direct: true } });
    await flushPromises();
    expect(wrapper.find("[data-testid='visibility']").exists()).toBe(false);
    expect(wrapper.get(".compose__private").text()).toContain("Direct");
    await wrapper.get("[data-testid='compose-text']").setValue("hello dm");
    await wrapper.get("[data-testid='post']").trigger("click");
    await flushPromises();
    const body = JSON.parse(spy.mock.calls[0][1]!.body as string);
    expect(body.visibility).toBe("direct");
  });

  it("a direct draft hides the visibility picker as well", async () => {
    useComposeStore().update({ visibility: "direct" });
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    expect(wrapper.find("[data-testid='visibility']").exists()).toBe(false);
    expect(wrapper.find(".compose__private").exists()).toBe(true);
  });

  it("keeps a persisted channel target when stale reply context is stripped", async () => {
    mockPost();
    const compose = useComposeStore();
    compose.openGroup({ id: "20", acct: "rust@x.test" });
    compose.update({ text: "channel post" });
    // A reload leaves contextIsLive false; the standalone composer strips
    // inherited reply context but keeps the explicit channel audience.
    compose.contextIsLive = false;
    const { wrapper } = mountWith(ComposeBox, {
      props: { standalone: true },
    });
    await flushPromises();
    expect(compose.draft.groupId).toBe("20");
    expect(compose.draft.groupAcct).toBe("rust@x.test");
    expect(wrapper.get("[data-testid='channel-chip']").text()).toContain(
      "!rust@x.test",
    );
  });

  it("options selects are captioned and their choices carry icons", async () => {
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    const visOptions = wrapper
      .get("[data-testid='visibility']")
      .findAll("option")
      .map((o) => o.text());
    expect(visOptions[0]).toContain("🌐");
    expect(visOptions[0]).toContain("Public");
    expect(visOptions[4]).toContain("✉️");
    expect(visOptions[4]).toContain("Direct");
    const ptOptions = wrapper
      .get("[data-testid='post-type']")
      .findAll("option")
      .map((o) => o.text());
    expect(ptOptions[0]).toContain("📝");
    expect(ptOptions[1]).toContain("📄");
  });

  it("account defaults never clobber a seeded direct draft", async () => {
    // The old bug: an empty seeded DM draft took `default_visibility`
    // on mount and silently flipped to public.
    useSettingsStore().settings = { default_visibility: "public" } as never;
    useComposeStore().update({ visibility: "direct" });
    mountWith(ComposeBox);
    await flushPromises();
    expect(useComposeStore().draft.visibility).toBe("direct");
  });

  it("an untouched draft still takes the account default", async () => {
    useSettingsStore().settings = {
      default_visibility: "unlisted",
    } as never;
    mountWith(ComposeBox);
    await flushPromises();
    expect(useComposeStore().draft.visibility).toBe("unlisted");
  });

  it("an untouched draft takes the account default content type", async () => {
    useSettingsStore().settings = {
      effective_content_type: "text/markdown",
    } as never;
    mountWith(ComposeBox);
    await flushPromises();
    expect(useComposeStore().draft.contentType).toBe("text/markdown");
  });

  it("a deliberately picked content type is not clobbered", async () => {
    useSettingsStore().settings = {
      effective_content_type: "text/plain",
    } as never;
    useComposeStore().update({ contentType: "text/markdown" });
    mountWith(ComposeBox);
    await flushPromises();
    expect(useComposeStore().draft.contentType).toBe("text/markdown");
  });

  it("a seeded reply draft takes the account default content type", async () => {
    useSettingsStore().settings = {
      effective_content_type: "text/markdown",
    } as never;
    const compose = useComposeStore();
    compose.openReply({
      id: "1",
      account: { acct: "alice" },
      mentions: [],
    } as never);
    mountWith(ComposeBox);
    await flushPromises();
    expect(compose.draft.contentType).toBe("text/markdown");
  });

  it("a draft with user text keeps its content type", async () => {
    useSettingsStore().settings = {
      effective_content_type: "text/markdown",
    } as never;
    const compose = useComposeStore();
    compose.update({ text: "already writing" });
    mountWith(ComposeBox);
    await flushPromises();
    expect(compose.draft.contentType).toBe("text/plain");
  });

  it("settings landing after mount still apply the default", async () => {
    const compose = useComposeStore();
    mountWith(ComposeBox);
    await flushPromises();
    expect(compose.draft.contentType).toBe("text/plain");
    useSettingsStore().settings = {
      effective_content_type: "text/markdown",
    } as never;
    await flushPromises();
    expect(compose.draft.contentType).toBe("text/markdown");
  });

  it("the emoji picker inserts the picked unicode at the caret", async () => {
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    const text = wrapper.get("[data-testid='compose-text']");
    await text.setValue("hello world");
    (text.element as HTMLTextAreaElement).setSelectionRange(5, 5);
    await wrapper.get("button[aria-label='Emoji']").trigger("click");
    const picker = wrapper.get("[data-testid='emoji-picker']");
    // Even with no custom emoji the unicode catalogue is offered.
    expect(picker.text()).toContain("Smileys & emotion");
    const glyph = picker
      .findAll(".emoji-picker__glyph")
      .find((g) => g.text() === "😀");
    expect(glyph).toBeTruthy();
    await glyph!.trigger("click");
    expect(useComposeStore().draft.text).toBe("hello😀 world");
    expect(wrapper.find("[data-testid='emoji-picker']").exists()).toBe(false);
  });

  it("a :token offers emoji rows and a click inserts the char", async () => {
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    await wrapper.get("[data-testid='compose-text']").setValue("hi :smi");
    await flushPromises();
    const items = wrapper.findAll(".text-ac__item");
    expect(items.length).toBeGreaterThan(0);
    const row = items.find((i) => i.text() === "😄:smile:");
    expect(row).toBeTruthy();
    await row!.trigger("mousedown");
    expect(useComposeStore().draft.text).toBe("hi 😄");
    expect(wrapper.find("[data-testid='text-ac']").exists()).toBe(false);
  });

  it("a :token also completes custom emoji as :shortcode:", async () => {
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    await wrapper.get("[data-testid='compose-text']").setValue(":blo");
    await flushPromises();
    const row = wrapper
      .findAll(".text-ac__item")
      .find((i) => i.text() === ":blob:");
    expect(row).toBeTruthy();
    await row!.trigger("mousedown");
    expect(useComposeStore().draft.text).toBe(":blob:");
  });

  it("picker-invisible emoji are not suggested by :completion", async () => {
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    await wrapper.get("[data-testid='compose-text']").setValue(":hid");
    await flushPromises();
    expect(wrapper.find("[data-testid='text-ac']").exists()).toBe(false);
  });

  it("a #token queries hashtags and a click inserts #name ", async () => {
    const spy = mockSearch(ACCOUNTS, [{ name: "devops" }]);
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    await wrapper.get("[data-testid='compose-text']").setValue("hi #dev");
    await waitSuggest();
    await flushPromises();
    expect(String(spy.mock.calls.at(-1)![0])).toContain(
      "/api/v2/search?q=dev&type=hashtags",
    );
    const row = wrapper
      .findAll(".text-ac__item")
      .find((i) => i.text() === "#devops");
    expect(row).toBeTruthy();
    await row!.trigger("mousedown");
    expect(useComposeStore().draft.text).toBe("hi #devops ");
  });

  it("mid-word : and # do not trigger the dropdown", async () => {
    const spy = mockSearch(ACCOUNTS, [{ name: "devops" }]);
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    await wrapper
      .get("[data-testid='compose-text']")
      .setValue("time:12:30 and C# code");
    await waitSuggest();
    await flushPromises();
    expect(wrapper.find("[data-testid='text-ac']").exists()).toBe(false);
    expect(
      spy.mock.calls.filter(([u]) => String(u).includes("/api/v2/search")),
    ).toHaveLength(0);
  });

  it("an untouched draft takes the account default post type", async () => {
    useSettingsStore().settings = {
      effective_post_type: "article",
    } as never;
    mountWith(ComposeBox);
    await flushPromises();
    expect(useComposeStore().draft.postType).toBe("article");
  });

  it("article mode requires a title and submits the article fields", async () => {
    const spy = mockPost({ id: "9" });
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    await wrapper.get("[data-testid='post-type']").setValue("article");
    expect(wrapper.find("[data-testid='article-title']").exists()).toBe(true);
    expect(wrapper.find("[data-testid='article-summary']").exists()).toBe(true);
    // No title yet — post stays disabled even with body text.
    await wrapper.get("[data-testid='compose-text']").setValue("body");
    expect(
      wrapper.get("[data-testid='post']").attributes("disabled"),
    ).toBeDefined();
    await wrapper.get("[data-testid='article-title']").setValue("My Post");
    await wrapper.get("[data-testid='article-summary']").setValue("Teaser");
    await wrapper.get("[data-testid='post']").trigger("click");
    await flushPromises();
    const body = JSON.parse(spy.mock.calls[0][1]!.body as string);
    expect(body.post_type).toBe("article");
    expect(body.title).toBe("My Post");
    expect(body.summary).toBe("Teaser");
  });

  it("switching back to note clears the article fields", async () => {
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    const select = wrapper.get("[data-testid='post-type']");
    await select.setValue("article");
    await wrapper.get("[data-testid='article-title']").setValue("T");
    await select.setValue("note");
    const d = useComposeStore().draft;
    expect(d.postType).toBe("note");
    expect(d.title).toBe("");
    expect(d.summary).toBe("");
    expect(d.coverMediaId).toBeNull();
    expect(wrapper.find("[data-testid='article-title']").exists()).toBe(false);
  });

  it("event mode posts an Event status with the serialized payload", async () => {
    const spy = mockPost();
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    await wrapper.get("[data-testid='event-toggle']").trigger("click");
    await flushPromises();
    expect(wrapper.find("[data-testid='event-builder']").exists()).toBe(true);
    // Post is disabled until the event has a name and a start time.
    expect(
      wrapper.get("[data-testid='post']").attributes("disabled"),
    ).toBeDefined();
    await wrapper.get("[data-testid='event-name']").setValue("Gig night");
    await wrapper
      .get("[data-testid='event-start']")
      .setValue("2030-06-01T18:00");
    await wrapper.get("[data-testid='post']").trigger("click");
    await flushPromises();
    const body = JSON.parse(spy.mock.calls[0][1]!.body as string);
    expect(body.post_type).toBe("event");
    expect(body.title).toBe("Gig night");
    expect(body.event.timezone).toBeTruthy();
    expect(body.event.start_time).toMatch(
      /^2030-06-01T18:00:00[+-]\d{2}:\d{2}$/,
    );
    expect(body.event.status).toBe("scheduled");
    expect(body.poll).toBeUndefined();
    expect(body.in_reply_to_id).toBeUndefined();
  });

  it("toggling event off returns to a note and keeps the title", async () => {
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    await wrapper.get("[data-testid='event-toggle']").trigger("click");
    await wrapper.get("[data-testid='event-name']").setValue("Gig night");
    await wrapper.get("[data-testid='event-toggle']").trigger("click");
    const d = useComposeStore().draft;
    expect(d.postType).toBe("note");
    expect(d.event).toBeNull();
    expect(d.title).toBe("Gig night");
    expect(wrapper.find("[data-testid='event-builder']").exists()).toBe(false);
  });

  it("offers the event type only once the instance confirms it", async () => {
    let resolveInst!: (v: unknown) => void;
    vi.mocked(getInstance).mockImplementationOnce(
      () => new Promise((r) => (resolveInst = r)) as never,
    );
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    const options = () =>
      wrapper
        .findAll("[data-testid='post-type'] option")
        .map((o) => o.attributes("value"));
    // Off until the response lands — an older server never answers
    // with the flag, so a missing response must not expose the type.
    expect(options()).toEqual(["note", "article"]);
    expect(wrapper.find("[data-testid='event-toggle']").exists()).toBe(false);

    resolveInst({ yonder: { events_enabled: true } });
    await flushPromises();
    expect(options()).toEqual(["note", "article", "event"]);
    expect(wrapper.find("[data-testid='event-toggle']").exists()).toBe(true);
  });

  it("hides the event type when the instance disables events", async () => {
    vi.mocked(getInstance).mockResolvedValueOnce({
      yonder: { events_enabled: false },
    } as never);
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    expect(
      wrapper
        .findAll("[data-testid='post-type'] option")
        .map((o) => o.attributes("value")),
    ).toEqual(["note", "article"]);
    expect(wrapper.find("[data-testid='event-toggle']").exists()).toBe(false);
  });

  it("adapts group drafts and submits the selected audience scope", async () => {
    const spy = mockPost();
    const compose = useComposeStore();
    compose.openGroup({ id: "20", acct: "rust@x.test" });
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();

    const visValues = wrapper
      .get("[data-testid='visibility']")
      .findAll("option")
      .map((o) => o.attributes("value"));
    expect(visValues).not.toContain("direct");
    const typeValues = wrapper
      .get("[data-testid='post-type']")
      .findAll("option")
      .map((o) => o.attributes("value"));
    expect(typeValues).toEqual(["note"]);
    expect(
      wrapper.get("[data-testid='poll-toggle']").attributes("disabled"),
    ).toBeDefined();

    await wrapper.get("[data-testid='compose-text']").setValue("group post");
    await wrapper.get("[data-testid='group-audience']").setValue("combined");
    await wrapper.get("[data-testid='post']").trigger("click");
    await flushPromises();
    const body = JSON.parse(
      (spy.mock.calls[0][1] as RequestInit).body as string,
    );
    expect(body.group_id).toBe("20");
    expect(body.visibility).toBe("private");
    expect(body.group_audience).toBe("combined");
    expect(body.post_type).toBe("note");
  });

  it("uses the account default quote policy when the draft is untouched", async () => {
    useSettingsStore().settings = { quote_policy: "followers" } as never;
    const spy = mockPost();
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();

    const select = wrapper.get<HTMLSelectElement>(
      "[data-testid='quote-policy']",
    );
    expect(select.element.value).toBe("followers");
    await wrapper.get("[data-testid='compose-text']").setValue("hello");
    await wrapper.get("[data-testid='post']").trigger("click");
    await flushPromises();
    const body = JSON.parse(
      (spy.mock.calls[0][1] as RequestInit).body as string,
    );
    expect(body.quote_policy).toBe("followers");
  });

  it("submits the explicitly selected quote policy", async () => {
    const spy = mockPost();
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();

    await wrapper.get("[data-testid='quote-policy']").setValue("nobody");
    await wrapper.get("[data-testid='compose-text']").setValue("hello");
    await wrapper.get("[data-testid='post']").trigger("click");
    await flushPromises();
    const body = JSON.parse(
      (spy.mock.calls[0][1] as RequestInit).body as string,
    );
    expect(body.quote_policy).toBe("nobody");
  });

  it("hides and omits the quote policy for direct messages", async () => {
    useSettingsStore().settings = { quote_policy: "local" } as never;
    const spy = mockPost();
    const { wrapper } = mountWith(ComposeBox, { props: { direct: true } });
    await flushPromises();

    expect(wrapper.find("[data-testid='quote-policy']").exists()).toBe(false);
    await wrapper.get("[data-testid='compose-text']").setValue("hello dm");
    await wrapper.get("[data-testid='post']").trigger("click");
    await flushPromises();
    const body = JSON.parse(
      (spy.mock.calls[0][1] as RequestInit).body as string,
    );
    expect(body.visibility).toBe("direct");
    expect(body.quote_policy).toBeUndefined();
  });

  it("prefills the stored quote policy when editing a status", async () => {
    const status = {
      id: "9",
      content: "<p>edited body</p>",
      media_attachments: [],
      spoiler_text: "",
      sensitive: false,
      language: "en",
      visibility: "public",
      tags: [],
      yonder: { quote_policy: "local" },
    };
    vi.spyOn(globalThis, "fetch").mockImplementation(() =>
      Promise.resolve(new Response(JSON.stringify(status), { status: 200 })),
    );
    const router = createRouter({
      history: createMemoryHistory(),
      routes: [{ path: "/compose", component: ComposeBox }],
    });
    await router.push("/compose?edit=9");
    await router.isReady();
    const wrapper = mount(ComposeBox, {
      global: { plugins: [i18n, router] },
    });
    await flushPromises();

    expect(
      wrapper.get<HTMLSelectElement>("[data-testid='quote-policy']").element
        .value,
    ).toBe("local");
  });

  it("falls back to the effective quote policy when editing", async () => {
    const status = {
      id: "10",
      content: "<p>edited body</p>",
      media_attachments: [],
      spoiler_text: "",
      sensitive: false,
      language: "en",
      visibility: "public",
      tags: [],
      yonder: { effective_quote_policy: "mentioned" },
    };
    vi.spyOn(globalThis, "fetch").mockImplementation(() =>
      Promise.resolve(new Response(JSON.stringify(status), { status: 200 })),
    );
    const router = createRouter({
      history: createMemoryHistory(),
      routes: [{ path: "/compose", component: ComposeBox }],
    });
    await router.push("/compose?edit=10");
    await router.isReady();
    const wrapper = mount(ComposeBox, {
      global: { plugins: [i18n, router] },
    });
    await flushPromises();

    expect(
      wrapper.get<HTMLSelectElement>("[data-testid='quote-policy']").element
        .value,
    ).toBe("mentioned");
  });

  it("uses the account default reply policy when the draft is untouched", async () => {
    useSettingsStore().settings = { reply_policy: "followers" } as never;
    const spy = mockPost();
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();

    const select = wrapper.get<HTMLSelectElement>(
      "[data-testid='reply-policy']",
    );
    expect(select.element.value).toBe("followers");
    await wrapper.get("[data-testid='compose-text']").setValue("hello");
    await wrapper.get("[data-testid='post']").trigger("click");
    await flushPromises();
    const body = JSON.parse(
      (spy.mock.calls[0][1] as RequestInit).body as string,
    );
    expect(body.reply_policy).toBe("followers");
  });

  it("submits the explicitly selected reply policy", async () => {
    const spy = mockPost();
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();

    await wrapper.get("[data-testid='reply-policy']").setValue("nobody");
    await wrapper.get("[data-testid='compose-text']").setValue("hello");
    await wrapper.get("[data-testid='post']").trigger("click");
    await flushPromises();
    const body = JSON.parse(
      (spy.mock.calls[0][1] as RequestInit).body as string,
    );
    expect(body.reply_policy).toBe("nobody");
  });

  it("hides and omits the reply policy for direct messages", async () => {
    useSettingsStore().settings = { reply_policy: "local" } as never;
    const spy = mockPost();
    const { wrapper } = mountWith(ComposeBox, { props: { direct: true } });
    await flushPromises();

    expect(wrapper.find("[data-testid='reply-policy']").exists()).toBe(false);
    await wrapper.get("[data-testid='compose-text']").setValue("hello dm");
    await wrapper.get("[data-testid='post']").trigger("click");
    await flushPromises();
    const body = JSON.parse(
      (spy.mock.calls[0][1] as RequestInit).body as string,
    );
    expect(body.reply_policy).toBeUndefined();
  });

  it("prefills the stored reply policy when editing a status", async () => {
    const status = {
      id: "11",
      content: "<p>edited body</p>",
      media_attachments: [],
      spoiler_text: "",
      sensitive: false,
      language: "en",
      visibility: "public",
      tags: [],
      yonder: { reply_policy: "local" },
    };
    vi.spyOn(globalThis, "fetch").mockImplementation(() =>
      Promise.resolve(new Response(JSON.stringify(status), { status: 200 })),
    );
    const router = createRouter({
      history: createMemoryHistory(),
      routes: [{ path: "/compose", component: ComposeBox }],
    });
    await router.push("/compose?edit=11");
    await router.isReady();
    const wrapper = mount(ComposeBox, {
      global: { plugins: [i18n, router] },
    });
    await flushPromises();

    expect(
      wrapper.get<HTMLSelectElement>("[data-testid='reply-policy']").element
        .value,
    ).toBe("local");
  });

  it("falls back to the effective reply policy when editing", async () => {
    const status = {
      id: "12",
      content: "<p>edited body</p>",
      media_attachments: [],
      spoiler_text: "",
      sensitive: false,
      language: "en",
      visibility: "public",
      tags: [],
      yonder: { effective_reply_policy: "mentioned" },
    };
    vi.spyOn(globalThis, "fetch").mockImplementation(() =>
      Promise.resolve(new Response(JSON.stringify(status), { status: 200 })),
    );
    const router = createRouter({
      history: createMemoryHistory(),
      routes: [{ path: "/compose", component: ComposeBox }],
    });
    await router.push("/compose?edit=12");
    await router.isReady();
    const wrapper = mount(ComposeBox, {
      global: { plugins: [i18n, router] },
    });
    await flushPromises();

    expect(
      wrapper.get<HTMLSelectElement>("[data-testid='reply-policy']").element
        .value,
    ).toBe("mentioned");
  });
});

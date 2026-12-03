import { beforeEach, describe, expect, it, vi } from "vitest";
import { flushPromises } from "@vue/test-utils";
import { mountWith } from "@/test/render";
import { useAuthStore } from "@/stores/auth";
import { useComposeStore } from "@/stores/compose";
import GroupsPage from "./GroupsPage.vue";
import GroupPage from "./GroupPage.vue";
import ComposeBox from "@/components/compose/ComposeBox.vue";
import StatusCard from "@/components/status/StatusCard.vue";
import SearchPage from "./SearchPage.vue";
import type { Account, Relationship, Status } from "@/api/entities";

vi.mock("@/api/emojis", () => ({
  customEmojis: vi.fn().mockResolvedValue([]),
}));

function group(over: Partial<Account> = {}): Account {
  return {
    id: "20",
    username: "rust",
    acct: "rust",
    display_name: "Rust",
    avatar: "",
    header: "",
    note: "<p>Rust community</p>",
    url: "https://x.test/c/rust",
    created_at: "2024-01-01T00:00:00Z",
    followers_count: 12,
    following_count: 0,
    statuses_count: 4,
    emojis: [],
    fields: [],
    locked: false,
    bot: false,
    discoverable: true,
    group: true,
    yonder: {
      group: {
        is_local: true,
        posting_policy: "anyone",
        downvote_policy: "all",
        rules: "Be kind",
        owner: "1",
        moderators: ["1"],
      },
    },
    ...over,
  } as Account;
}

function status(over: Partial<Status> = {}): Status {
  return {
    id: "10",
    uri: "https://x.test/s/10",
    url: "https://x.test/s/10",
    account: {
      id: "2",
      username: "alice",
      acct: "alice",
      display_name: "Alice",
      avatar: "",
      url: "https://x.test/@alice",
    } as Account,
    content: "<p>body</p>",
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

function json(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), { status });
}

/** Endpoint-routing fetch mock for the group feature surfaces. */
function mockGroupApi(
  fail: {
    threads?: boolean;
    lookup?: number;
    follow?: boolean;
    downvote?: boolean;
    emptySubscribed?: boolean;
  } = {},
  groupOver: Partial<Account> = {},
  searchAccounts: Account[] | null = null,
  relationship: Relationship | null = null,
) {
  const g = group(groupOver);
  const spy = vi
    .spyOn(globalThis, "fetch")
    .mockImplementation((input, init) => {
      const url = new URL(String(input), location.origin);
      const path = url.pathname;
      if (path === "/api/v2/instance")
        return Promise.resolve(json({ yonder: { groups_enabled: true } }));
      if (
        path === "/api/v1/yonder/groups" &&
        (init?.method ?? "GET") === "GET"
      ) {
        if (
          fail.emptySubscribed &&
          url.searchParams.get("scope") === "subscribed"
        )
          return Promise.resolve(json([]));
        return Promise.resolve(json([g]));
      }
      if (path === "/api/v1/yonder/groups" && init?.method === "POST")
        return Promise.resolve(json(g));
      if (path === "/api/v1/yonder/groups/20") return Promise.resolve(json(g));
      if (path === "/api/v1/accounts/20/follow" && fail.follow)
        return Promise.resolve(json({ error: "follow failed" }, 500));
      if (path === "/api/v1/yonder/statuses/10/downvote") {
        if (fail.downvote)
          return Promise.resolve(json({ error: "vote failed" }, 500));
        return Promise.resolve(
          json(
            status({
              yonder: {
                votes: { up: 4, down: 2, score: 2, my_vote: -1 },
              } as never,
            }),
          ),
        );
      }
      if (path === "/api/v1/yonder/groups/20/moderators")
        return Promise.resolve(json([]));
      if (path === "/api/v1/yonder/groups/20/transfer")
        return Promise.resolve(json({ ok: true, transferred: true }));
      if (path === "/api/v1/accounts/lookup") {
        if (fail.lookup)
          return Promise.resolve(json({ error: "boom" }, fail.lookup));
        return Promise.resolve(json(g));
      }
      if (path === "/api/v1/accounts/20/statuses")
        return Promise.resolve(json([]));
      if (path === "/api/v1/accounts/relationships")
        return Promise.resolve(json(relationship ? [relationship] : []));
      if (
        path === "/api/v1/accounts/20/subscribe" ||
        path === "/api/v1/accounts/20/unsubscribe"
      )
        return Promise.resolve(
          json({
            ...(relationship ?? {}),
            id: "20",
            following: true,
            subscribing: path.endsWith("/subscribe"),
          }),
        );
      if (path === "/api/v1/yonder/threads") {
        if (fail.threads)
          return Promise.resolve(json({ error: "threads boom" }, 500));
        return Promise.resolve(json([]));
      }
      if (path === "/api/v2/search")
        return Promise.resolve(
          json({ accounts: searchAccounts ?? [g], statuses: [], hashtags: [] }),
        );
      if (path === "/api/v1/statuses" && init?.method === "POST")
        return Promise.resolve(json(status({ id: "99" })));
      return Promise.resolve(json({ error: "not found" }, 404));
    });
  return { spy, group: g };
}

function signIn() {
  const auth = useAuthStore();
  auth.setToken("t");
  auth.account = { id: "1", acct: "mod", username: "mod" } as never;
  auth.role = "user";
}

async function openGroupMenu(
  wrapper: ReturnType<typeof mountWith>["wrapper"],
): Promise<HTMLElement[]> {
  const trigger = wrapper.find(".menu__trigger");
  expect(trigger.exists()).toBe(true);
  await trigger.trigger("click");
  await flushPromises();
  const menus = document.querySelectorAll<HTMLElement>("[role='menu']");
  const menu = menus[menus.length - 1];
  expect(menu).toBeTruthy();
  return [...menu.querySelectorAll<HTMLElement>("[role='menuitem']")];
}

async function clickGroupMenuItem(
  wrapper: ReturnType<typeof mountWith>["wrapper"],
  label: string,
) {
  const item = (await openGroupMenu(wrapper)).find(
    (el) => el.textContent?.trim() === label,
  );
  expect(item, label).toBeTruthy();
  item!.click();
  await flushPromises();
}

describe("groups feature", () => {
  beforeEach(() => {
    vi.restoreAllMocks();
    localStorage.clear();
    signIn();
  });

  it("lists communities as ! channels", async () => {
    mockGroupApi();
    const { wrapper } = mountWith(GroupsPage);
    await flushPromises();
    expect(wrapper.text()).toContain("Rust");
    expect(wrapper.text()).toContain("!rust");
    expect(wrapper.text()).toContain("Follow");
  });

  it("defaults to subscribed communities when the viewer has memberships", async () => {
    const { spy } = mockGroupApi();
    const { wrapper } = mountWith(GroupsPage);
    await flushPromises();
    const directory = spy.mock.calls
      .map(([input]) => decodeURIComponent(String(input)))
      .find((input) => input.includes("/api/v1/yonder/groups?"));
    expect(directory).toContain("scope=subscribed");
    expect(directory).toContain("include_requested=true");
    const tab = wrapper
      .findAll("button")
      .find((b) => b.text() === "Subscribed");
    expect(tab?.attributes("aria-pressed")).toBe("true");
  });

  it("falls back to all communities when nothing is subscribed or requested", async () => {
    const { spy } = mockGroupApi({ emptySubscribed: true });
    const { wrapper } = mountWith(GroupsPage);
    await flushPromises();
    await flushPromises();
    const directories = spy.mock.calls
      .map(([input]) => decodeURIComponent(String(input)))
      .filter((input) => input.includes("/api/v1/yonder/groups?"));
    expect(directories[0]).toContain("scope=subscribed");
    expect(directories.at(-1)).toContain("scope=all");
    const tab = wrapper.findAll("button").find((b) => b.text() === "All");
    expect(tab?.attributes("aria-pressed")).toBe("true");
  });

  it("does not fall back after subscribed is selected manually", async () => {
    const { spy } = mockGroupApi({ emptySubscribed: true });
    const { wrapper } = mountWith(GroupsPage);
    await flushPromises();
    await flushPromises();
    const tab = wrapper
      .findAll("button")
      .find((b) => b.text() === "Subscribed");
    expect(tab).toBeTruthy();
    await tab!.trigger("click");
    await flushPromises();
    expect(tab!.attributes("aria-pressed")).toBe("true");
    const directories = spy.mock.calls
      .map(([input]) => decodeURIComponent(String(input)))
      .filter((input) => input.includes("/api/v1/yonder/groups?"));
    expect(directories.at(-1)).toContain("scope=subscribed");
  });

  it("validates the create dialog username client-side", async () => {
    mockGroupApi();
    const { wrapper } = mountWith(GroupsPage);
    await flushPromises();
    await wrapper.get("[data-testid='create-group']").trigger("click");
    await flushPromises();
    const input = document.body.querySelector<HTMLInputElement>("input");
    expect(input).toBeTruthy();
    input!.value = "bad-name";
    input!.dispatchEvent(new Event("input"));
    await flushPromises();
    expect(document.body.textContent).toContain(
      "Only letters, numbers and underscores are allowed.",
    );
  });

  it("loads a group page and New thread seeds an explicit channel draft", async () => {
    mockGroupApi();
    const { wrapper, router } = mountWith(GroupPage);
    await router.push("/c/rust");
    await flushPromises();
    expect(wrapper.text()).toContain("Rust");
    expect(wrapper.text()).toContain("!rust");
    const button = wrapper
      .findAll("button")
      .find((b) => b.text() === "New thread");
    expect(button).toBeTruthy();
    await button!.trigger("click");
    expect(useComposeStore().draft.groupId).toBe("20");
    expect(useComposeStore().draft.groupAcct).toBe("rust");
  });

  it("stacks identity below the hero row and moves secondary actions to a menu", async () => {
    mockGroupApi();
    const { wrapper, router } = mountWith(GroupPage);
    await router.push("/c/rust");
    await flushPromises();

    expect(wrapper.find(".actor-hero__top .group-hero__name").exists()).toBe(
      false,
    );
    expect(wrapper.find(".actor-hero > .group-hero__name").exists()).toBe(true);
    const directActions = wrapper
      .findAll(".actor-hero__actions > button")
      .map((b) => b.text());
    expect(directActions).toEqual(["Follow", "New thread"]);

    const items = await openGroupMenu(wrapper);
    const labels = items.map((el) => el.textContent?.trim());
    expect(labels).toContain("Community settings");
    expect(labels).toContain("Transfer ownership");
  });

  it("hides New thread when the posting policy excludes the viewer", async () => {
    mockGroupApi(
      {},
      {
        yonder: {
          group: {
            is_local: true,
            posting_policy: "members",
            downvote_policy: "all",
            rules: "Be kind",
            owner: "99",
            moderators: ["99"],
          },
        },
      },
    );
    const { wrapper, router } = mountWith(GroupPage);
    await router.push("/c/rust");
    await flushPromises();
    expect(wrapper.text()).toContain("Rust");
    expect(
      wrapper.findAll("button").some((b) => b.text() === "New thread"),
    ).toBe(false);
  });

  it("owner settings load raw fields and PATCH the group", async () => {
    const { spy } = mockGroupApi();
    const { wrapper, router } = mountWith(GroupPage);
    await router.push("/c/rust");
    await flushPromises();
    await clickGroupMenuItem(wrapper, "Community settings");
    await flushPromises();
    const panels = document.body.querySelectorAll(".modal__panel");
    const panel = panels[panels.length - 1];
    const textareas = panel.querySelectorAll<HTMLTextAreaElement>("textarea");
    expect(textareas[0]?.value).toBe(""); // raw bio fixture is empty, not rendered HTML
    expect(textareas[1]?.value).toBe("Be kind");
    const save = [...panel.querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => b.textContent === "Save",
    );
    expect(save).toBeTruthy();
    save!.click();
    await flushPromises();
    const patch = spy.mock.calls.find(
      ([input, init]) =>
        String(input).includes("/api/v1/yonder/groups/20") &&
        init?.method === "PATCH",
    );
    expect(patch).toBeTruthy();
    const body = JSON.parse(patch![1]!.body as string);
    expect(body.rules).toBe("Be kind");
    expect(body.posting_policy).toBe("anyone");
    expect(body.downvote_policy).toBe("all");
  });

  it("moderator autocomplete pick submits the account id", async () => {
    const person = {
      id: "42",
      username: "fabio",
      acct: "fabio@lemmy.example",
      display_name: "Fabio",
      avatar: "",
      url: "https://lemmy.example/u/fabio",
      emojis: [],
    } as never;
    const { spy } = mockGroupApi({}, {}, [person]);
    const { wrapper, router } = mountWith(GroupPage);
    await router.push("/c/rust");
    await flushPromises();
    await clickGroupMenuItem(wrapper, "Community settings");
    await flushPromises();
    const panels = document.body.querySelectorAll(".modal__panel");
    const panel = panels[panels.length - 1];
    const input = panel.querySelector<HTMLInputElement>(".account-pick input");
    expect(input).toBeTruthy();
    input!.value = "fab";
    input!.dispatchEvent(new Event("input"));
    await new Promise((r) => setTimeout(r, 350));
    await flushPromises();
    // The autocomplete hits the accounts search in prefix mode and
    // never resolves remotely per keystroke.
    const search = spy.mock.calls.find(([input]) =>
      String(input).includes("/api/v2/search"),
    );
    expect(search).toBeTruthy();
    const url = new URL(String(search![0]), location.origin);
    expect(url.searchParams.get("type")).toBe("accounts");
    expect(url.searchParams.get("resolve")).not.toBe("true");
    const option = panel.querySelector<HTMLElement>(
      ".account-pick__suggestion",
    );
    expect(option?.textContent).toContain("@fabio@lemmy.example");
    option!.click();
    await flushPromises();
    expect(input!.value).toBe("@fabio@lemmy.example");
    const add = [...panel.querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => b.textContent === "Add",
    );
    add!.click();
    await flushPromises();
    const post = spy.mock.calls.find(
      ([input, init]) =>
        String(input).includes("/api/v1/yonder/groups/20/moderators") &&
        init?.method === "POST",
    );
    expect(post).toBeTruthy();
    expect(JSON.parse(post![1]!.body as string)).toEqual({
      account_id: "42",
    });
  });

  it("free-text moderator input submits a server-resolved query", async () => {
    const { spy } = mockGroupApi();
    const { wrapper, router } = mountWith(GroupPage);
    await router.push("/c/rust");
    await flushPromises();
    await clickGroupMenuItem(wrapper, "Community settings");
    await flushPromises();
    const panels = document.body.querySelectorAll(".modal__panel");
    const panel = panels[panels.length - 1];
    const input = panel.querySelector<HTMLInputElement>(".account-pick input");
    input!.value = "@newmod@lemmy.example";
    input!.dispatchEvent(new Event("input"));
    await flushPromises();
    const add = [...panel.querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => b.textContent === "Add",
    );
    add!.click();
    await flushPromises();
    const post = spy.mock.calls.find(
      ([input, init]) =>
        String(input).includes("/api/v1/yonder/groups/20/moderators") &&
        init?.method === "POST",
    );
    expect(post).toBeTruthy();
    expect(JSON.parse(post![1]!.body as string)).toEqual({
      query: "@newmod@lemmy.example",
    });
  });

  it("admins transfer ownership from the group page", async () => {
    const auth = useAuthStore();
    auth.role = "admin";
    const person = {
      id: "42",
      username: "fabio",
      acct: "fabio",
      display_name: "Fabio",
      avatar: "",
      url: "https://x.test/@fabio",
      emojis: [],
    } as never;
    const { spy } = mockGroupApi({}, {}, [person]);
    const { wrapper, router } = mountWith(GroupPage);
    await router.push("/c/rust");
    await flushPromises();
    await clickGroupMenuItem(wrapper, "Transfer ownership");
    await flushPromises();
    const panels = document.body.querySelectorAll(".modal__panel");
    const panel = panels[panels.length - 1];
    const input = panel.querySelector<HTMLInputElement>(".account-pick input");
    expect(input).toBeTruthy();
    input!.value = "fab";
    input!.dispatchEvent(new Event("input"));
    await new Promise((r) => setTimeout(r, 350));
    await flushPromises();
    const option = panel.querySelector<HTMLElement>(
      ".account-pick__suggestion",
    );
    expect(option?.textContent).toContain("@fabio");
    option!.click();
    await flushPromises();
    const confirm = [
      ...panel.querySelectorAll<HTMLButtonElement>("button"),
    ].find((b) => b.textContent === "Transfer");
    confirm!.click();
    await flushPromises();
    const post = spy.mock.calls.find(
      ([input, init]) =>
        String(input).includes("/api/v1/yonder/groups/20/transfer") &&
        init?.method === "POST",
    );
    expect(post).toBeTruthy();
    expect(JSON.parse(post![1]!.body as string)).toEqual({
      account_id: "42",
    });
  });

  it("hides ownership transfer from plain members but not the owner", async () => {
    // The signed-in user is neither the owner nor an admin — no transfer.
    mockGroupApi(
      {},
      {
        yonder: {
          group: {
            is_local: true,
            posting_policy: "anyone",
            downvote_policy: "all",
            rules: "Be kind",
            owner: "99",
            moderators: ["99"],
          },
        },
      },
      null,
      {
        id: "20",
        following: true,
        followed_by: false,
        blocking: false,
        muting: false,
        requested: false,
        note: "",
        subscribing: false,
      } as Relationship,
    );
    const { wrapper, router } = mountWith(GroupPage);
    await router.push("/c/rust");
    await flushPromises();
    const items = await openGroupMenu(wrapper);
    const labels = items.map((el) => el.textContent?.trim());
    expect(labels).toContain("Notify");
    expect(labels).not.toContain("Transfer ownership");
  });

  it("shows ownership transfer to the owner without the admin role", async () => {
    mockGroupApi();
    const { wrapper, router } = mountWith(GroupPage);
    await router.push("/c/rust");
    await flushPromises();
    const items = await openGroupMenu(wrapper);
    expect(
      items.some((el) => el.textContent?.trim() === "Transfer ownership"),
    ).toBe(true);
  });

  it("toggles notifications from the overflow menu", async () => {
    const { spy } = mockGroupApi({}, {}, null, {
      id: "20",
      following: true,
      followed_by: false,
      blocking: false,
      muting: false,
      requested: false,
      note: "",
      subscribing: false,
    } as Relationship);
    const { wrapper, router } = mountWith(GroupPage);
    await router.push("/c/rust");
    await flushPromises();
    await clickGroupMenuItem(wrapper, "Notify");
    const call = spy.mock.calls.find(
      ([input, init]) =>
        String(input).includes("/api/v1/accounts/20/subscribe") &&
        init?.method === "POST",
    );
    expect(call).toBeTruthy();
  });

  it("submits group_id and title from the composer", async () => {
    const { spy } = mockGroupApi();
    useComposeStore().openGroup({ id: "20", acct: "rust" });
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    expect(wrapper.get("[data-testid='channel-chip']").text()).toContain(
      "!rust",
    );
    await wrapper.get("[data-testid='thread-title']").setValue("Thread title");
    await wrapper.get("[data-testid='compose-text']").setValue("body");
    await wrapper.get("[data-testid='post']").trigger("click");
    await flushPromises();
    const post = spy.mock.calls.find(([input]) =>
      String(input).includes("/api/v1/statuses"),
    );
    expect(post).toBeTruthy();
    const body = JSON.parse(post![1]!.body as string);
    expect(body.group_id).toBe("20");
    expect(body.title).toBe("Thread title");
  });

  it("! autocomplete keeps the sigil in the query and inserts a channel mention", async () => {
    const { spy } = mockGroupApi();
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    await wrapper.get("[data-testid='compose-text']").setValue("!ru");
    await new Promise((r) => setTimeout(r, 300));
    await flushPromises();
    const search = spy.mock.calls.find(([input]) =>
      String(input).includes("/api/v2/search"),
    );
    expect(decodeURIComponent(String(search![0]))).toContain("q=!ru");
    const option = wrapper.find("[role='option']");
    expect(option.text()).toContain("!rust");
    expect(option.find(".text-ac__badge").text()).toBe("channel");
    await option.trigger("mousedown");
    expect(useComposeStore().draft.text).toBe("!rust ");
  });

  it("community scope filters refetch the directory", async () => {
    const { spy } = mockGroupApi();
    const { wrapper } = mountWith(GroupsPage);
    await flushPromises();
    const localTab = wrapper
      .findAll("button")
      .find((b) => b.text() === "This instance");
    expect(localTab).toBeTruthy();
    await localTab!.trigger("click");
    await flushPromises();
    const calls = spy.mock.calls
      .map(([input]) => String(input))
      .filter((input) => input.includes("/api/v1/yonder/groups?"))
      .map((input) => decodeURIComponent(input));
    expect(calls.some((input) => input.includes("scope=local"))).toBe(true);
  });

  it("resets the Mine filter when the viewer signs out", async () => {
    const { spy } = mockGroupApi();
    const { wrapper } = mountWith(GroupsPage);
    await flushPromises();
    const mine = wrapper.findAll("button").find((b) => b.text() === "Mine");
    expect(mine).toBeTruthy();
    await mine!.trigger("click");
    await flushPromises();
    useAuthStore().setToken(null);
    await flushPromises();
    expect(wrapper.findAll("button").some((b) => b.text() === "Mine")).toBe(
      false,
    );
    const calls = spy.mock.calls
      .map(([input]) => decodeURIComponent(String(input)))
      .filter((input) => input.includes("/api/v1/yonder/groups?"));
    expect(calls.at(-1)).toContain("scope=all");
  });

  it("the threads tab loads followed threads", async () => {
    const { spy } = mockGroupApi();
    const { wrapper } = mountWith(GroupsPage);
    await flushPromises();
    const tab = wrapper.findAll("button").find((b) => b.text() === "Threads");
    expect(tab).toBeTruthy();
    await tab!.trigger("click");
    await flushPromises();
    expect(
      spy.mock.calls.some(([input]) =>
        String(input).includes("/api/v1/yonder/threads"),
      ),
    ).toBe(true);
  });

  it("the channel picker searches the groups directory", async () => {
    const { spy } = mockGroupApi();
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    await wrapper.get("[data-testid='channel-picker']").trigger("click");
    await flushPromises();
    const input = document.body.querySelector<HTMLInputElement>(
      "[data-testid='channel-search']",
    );
    expect(input).toBeTruthy();
    input!.value = "rust";
    input!.dispatchEvent(new Event("input"));
    await new Promise((r) => setTimeout(r, 300));
    await flushPromises();
    const search = spy.mock.calls
      .map(([input]) => String(input))
      .find((input) => decodeURIComponent(input).includes("q=rust"));
    expect(search).toBeTruthy();
    expect(decodeURIComponent(search!)).toContain("scope=all");
  });

  it("renders the group chip and arrow-score control", () => {
    mockGroupApi();
    const s = status({
      yonder: {
        group: {
          id: "20",
          acct: "rust",
          display_name: "Rust",
          url: "https://x.test/c/rust",
          is_local: true,
        },
        votes: { up: 4, down: 1, score: 3, my_vote: 0 },
      } as never,
    });
    const { wrapper } = mountWith(StatusCard, { props: { status: s } });
    expect(wrapper.get("[data-testid='group-chip']").text()).toContain(
      "in !rust",
    );
    expect(wrapper.get("[data-testid='vote-score']").text()).toBe("3");
    expect(wrapper.find("[data-testid='upvote']").exists()).toBe(true);
    expect(wrapper.find("[data-testid='downvote']").exists()).toBe(true);
  });

  it("does not mistake a title-only group thread for a failed boost", () => {
    const s = status({
      content: "",
      yonder: {
        article: { title: "Title-only thread", summary: null, cover: null },
      } as never,
    });
    const { wrapper } = mountWith(StatusCard, { props: { status: s } });
    expect(wrapper.find("[data-testid='missing-boost-target']").exists()).toBe(
      false,
    );
    expect(wrapper.text()).toContain("Title-only thread");
  });

  it("downvotes through the Yonder extension endpoint", async () => {
    const { spy } = mockGroupApi();
    const s = status({
      yonder: {
        votes: { up: 4, down: 1, score: 3, my_vote: 0 },
      } as never,
    });
    const { wrapper } = mountWith(StatusCard, { props: { status: s } });
    await wrapper.get("[data-testid='downvote']").trigger("click");
    await flushPromises();
    const call = spy.mock.calls.find(
      ([input, init]) =>
        String(input).includes("/api/v1/yonder/statuses/10/downvote") &&
        init?.method === "POST",
    );
    expect(call).toBeTruthy();
    expect(wrapper.get("[data-testid='vote-score']").text()).toBe("2");
  });

  it("renders a placeholder instead of a blank unfetchable boost", () => {
    const s = status({
      content: "",
      media_attachments: [],
      poll: null,
      quote_id: null,
      yonder: { reblog_target_missing: true } as never,
    });
    const { wrapper } = mountWith(StatusCard, { props: { status: s } });
    expect(
      wrapper.get("[data-testid='missing-boost-target']").text(),
    ).toContain("could not be loaded");
  });

  it("renders group search results as channels", async () => {
    mockGroupApi();
    const { wrapper, router } = mountWith(SearchPage);
    await router.push({ name: "search", query: { q: "!rust" } });
    await flushPromises();
    expect(wrapper.text()).toContain("!rust");
    expect(wrapper.text()).toContain("channel");
    expect(wrapper.get("[data-testid='group-syntax-hint']").text()).toContain(
      "!name@domain",
    );
  });

  it("hides direct visibility for a channel until the channel is cleared", async () => {
    const { spy } = mockGroupApi();
    useComposeStore().openGroup({ id: "20", acct: "rust" });
    const { wrapper } = mountWith(ComposeBox);
    await flushPromises();
    expect(wrapper.find("[data-testid='channel-chip']").exists()).toBe(true);
    const groupedValues = wrapper
      .get("[data-testid='visibility']")
      .findAll("option")
      .map((o) => o.attributes("value"));
    expect(groupedValues).not.toContain("direct");
    await wrapper.get("[data-testid='channel-chip'] button").trigger("click");
    await flushPromises();
    expect(useComposeStore().draft.groupId).toBeNull();
    expect(wrapper.find("[data-testid='channel-chip']").exists()).toBe(false);
    const ungroupedValues = wrapper
      .get("[data-testid='visibility']")
      .findAll("option")
      .map((o) => o.attributes("value"));
    expect(ungroupedValues).toContain("direct");
    await wrapper.get("[data-testid='visibility']").setValue("direct");
    await wrapper.get("[data-testid='compose-text']").setValue("body");
    await wrapper.get("[data-testid='post']").trigger("click");
    await flushPromises();
    const post = spy.mock.calls.find(([input]) =>
      String(input).includes("/api/v1/statuses"),
    );
    expect(post).toBeTruthy();
    const body = JSON.parse(post![1]!.body as string);
    expect(body.visibility).toBe("direct");
    expect(body.group_id).toBeUndefined();
  });

  it("the threads tab surfaces a load failure instead of the empty state", async () => {
    mockGroupApi({ threads: true });
    const { wrapper } = mountWith(GroupsPage);
    await flushPromises();
    const tab = wrapper.findAll("button").find((b) => b.text() === "Threads");
    await tab!.trigger("click");
    await flushPromises();
    expect(wrapper.find("[role='alert']").exists()).toBe(true);
    expect(wrapper.text()).not.toContain(
      "You are not following any threads yet.",
    );
  });

  it("a failed follow surfaces an error instead of rejecting silently", async () => {
    mockGroupApi({ follow: true });
    const { wrapper } = mountWith(GroupsPage);
    await flushPromises();
    const followButton = wrapper
      .findAll("button")
      .find((b) => b.text() === "Follow");
    expect(followButton).toBeTruthy();
    await followButton!.trigger("click");
    await flushPromises();
    expect(wrapper.find("[role='alert']").exists()).toBe(true);
  });

  it("a server failure on the group page shows a retryable error, not 'not found'", async () => {
    mockGroupApi({ lookup: 500 });
    const { wrapper, router } = mountWith(GroupPage);
    await router.push("/c/rust");
    await flushPromises();
    expect(wrapper.text()).toContain("The community could not be loaded.");
    expect(wrapper.text()).not.toContain("Community not found.");
    expect(wrapper.findAll("button").some((b) => b.text() === "Retry")).toBe(
      true,
    );
  });

  it("a 404 on the group page still reads as 'not found'", async () => {
    mockGroupApi({ lookup: 404 });
    const { wrapper, router } = mountWith(GroupPage);
    await router.push("/c/rust");
    await flushPromises();
    expect(wrapper.text()).toContain("Community not found.");
    expect(wrapper.text()).not.toContain("The community could not be loaded.");
  });

  it("a failed forum follow surfaces an inline error", async () => {
    mockGroupApi({ follow: true });
    const { wrapper, router } = mountWith(GroupPage);
    await router.push("/c/rust");
    await flushPromises();
    const followButton = wrapper
      .findAll("button")
      .find((b) => b.text() === "Follow");
    expect(followButton).toBeTruthy();
    await followButton!.trigger("click");
    await flushPromises();
    expect(wrapper.get("[role='alert']").text()).toContain("follow failed");
  });

  it("a failed vote surfaces an inline error and keeps the score", async () => {
    mockGroupApi({ downvote: true });
    const s = status({
      yonder: {
        votes: { up: 4, down: 1, score: 3, my_vote: 0 },
      } as never,
    });
    const { wrapper } = mountWith(StatusCard, { props: { status: s } });
    await wrapper.get("[data-testid='downvote']").trigger("click");
    await flushPromises();
    expect(wrapper.get("[data-testid='status-action-error']").text()).toContain(
      "vote failed",
    );
    expect(wrapper.get("[data-testid='vote-score']").text()).toBe("3");
    expect(s.yonder?.votes?.my_vote).toBe(0);
  });
});

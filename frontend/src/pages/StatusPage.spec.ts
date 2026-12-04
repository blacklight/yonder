import { describe, expect, it, vi, beforeEach } from "vitest";
import { nextTick } from "vue";
import { flushPromises } from "@vue/test-utils";
import { mountWith } from "@/test/render";
import { useAuthStore } from "@/stores/auth";
import StatusPage from "./StatusPage.vue";
import type { Account, Status } from "@/api/entities";

vi.mock("@/api/client", async (orig) => {
  const m = await orig<typeof import("@/api/client")>();
  return { ...m, request: vi.fn() };
});
vi.mock("@/api/statuses", async (orig) => {
  const m = await orig<typeof import("@/api/statuses")>();
  return {
    ...m,
    getStatusContext: vi.fn(),
    fetchRemoteContext: vi.fn(),
  };
});
vi.mock("@/api/emojis", () => ({
  customEmojis: vi.fn().mockResolvedValue([]),
}));

import { request } from "@/api/client";
import { fetchRemoteContext, getStatusContext } from "@/api/statuses";

function account(over: Partial<Account> = {}): Account {
  return {
    id: "1",
    username: "alice",
    acct: "alice",
    display_name: "Alice",
    note: "",
    url: "https://x.test/@alice",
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
    ...over,
  } as Account;
}

function status(over: Partial<Status> = {}): Status {
  return {
    id: "10",
    uri: "https://remote.test/s/10",
    url: "https://remote.test/s/10",
    account: account(),
    content: "<p>opened post</p>",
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

const remoteStatus = () =>
  status({ account: account({ acct: "alice@remote.test" }) });

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

async function open(id = "10") {
  const { wrapper, router } = mountWith(StatusPage, { props: { id } });
  await router.push(`/statuses/${id}`);
  await flushPromises();
  return wrapper;
}

describe("StatusPage remote context", () => {
  beforeEach(() => {
    vi.mocked(request).mockReset();
    vi.mocked(getStatusContext).mockReset();
    vi.mocked(fetchRemoteContext).mockReset();
    vi.mocked(fetchRemoteContext).mockResolvedValue({
      imported: 0,
      scanned: 0,
      pages: 0,
      complete: true,
    });
    const auth = useAuthStore();
    auth.setToken("tk");
  });

  it("fetches the remote thread for remote statuses and re-reads the context", async () => {
    const s = remoteStatus();
    vi.mocked(request).mockImplementation((opts) =>
      opts.path === `/statuses/${s.id}`
        ? (Promise.resolve(s) as never)
        : (Promise.resolve({}) as never),
    );
    const ancestor = status({ id: "8", content: "<p>root post</p>" });
    vi.mocked(getStatusContext)
      .mockResolvedValueOnce({ ancestors: [], descendants: [] })
      .mockResolvedValue({ ancestors: [ancestor], descendants: [] });

    const wrapper = await open();

    expect(fetchRemoteContext).toHaveBeenCalledWith(s.id);
    // The initial context + the post-fetch refresh.
    expect(getStatusContext).toHaveBeenCalledTimes(2);
    await flushPromises();
    expect(wrapper.text()).toContain("root post");
  });

  it("does not fetch remote context for local statuses", async () => {
    const s = status(); // acct "alice" — local
    vi.mocked(request).mockResolvedValue(s as never);
    vi.mocked(getStatusContext).mockResolvedValue({
      ancestors: [],
      descendants: [],
    });

    await open();

    expect(fetchRemoteContext).not.toHaveBeenCalled();
  });

  it("does not fetch remote context when logged out", async () => {
    useAuthStore().setToken(null);
    const s = remoteStatus();
    vi.mocked(request).mockResolvedValue(s as never);
    vi.mocked(getStatusContext).mockResolvedValue({
      ancestors: [],
      descendants: [],
    });

    await open();

    expect(fetchRemoteContext).not.toHaveBeenCalled();
  });

  it("shows the remote-loading indicator while the fetch runs", async () => {
    const s = remoteStatus();
    vi.mocked(request).mockResolvedValue(s as never);
    vi.mocked(getStatusContext).mockResolvedValue({
      ancestors: [],
      descendants: [],
    });
    let resolveFetch!: (v: {
      imported: number;
      scanned: number;
      pages: number;
      complete: boolean;
    }) => void;
    vi.mocked(fetchRemoteContext).mockReturnValue(
      new Promise((r) => {
        resolveFetch = r;
      }),
    );

    const wrapper = await open();
    await nextTick();

    const row = wrapper.find(".remote-loading");
    expect(row.exists()).toBe(true);
    expect(row.attributes("role")).toBe("status");
    expect(row.text()).toContain("Fetching replies from the remote instance");
    expect(row.find(".spinner__wheel").exists()).toBe(true);

    resolveFetch({ imported: 0, scanned: 0, pages: 0, complete: true });
    await flushPromises();
    expect(wrapper.find(".remote-loading").exists()).toBe(false);
  });

  it("keeps the local thread when the remote fetch fails", async () => {
    const s = remoteStatus();
    vi.mocked(request).mockResolvedValue(s as never);
    vi.mocked(getStatusContext).mockResolvedValue({
      ancestors: [],
      descendants: [],
    });
    vi.mocked(fetchRemoteContext).mockRejectedValue(new Error("boom"));

    const wrapper = await open();

    expect(fetchRemoteContext).toHaveBeenCalledWith(s.id);
    expect(wrapper.text()).toContain("opened post");
    expect(wrapper.find(".remote-loading").exists()).toBe(false);
  });
});

describe("StatusPage thread subscription", () => {
  beforeEach(() => {
    vi.mocked(request).mockReset();
    vi.mocked(getStatusContext).mockReset();
    const auth = useAuthStore();
    auth.setToken("tk");
  });

  it("follows a thread and toggles reply notifications", async () => {
    const s = status();
    vi.mocked(getStatusContext).mockResolvedValue({
      ancestors: [],
      descendants: [],
    });
    let state = {
      root_id: s.id,
      following: false,
      in_timeline: false,
      notify: false,
    };
    vi.mocked(request).mockImplementation((opts) => {
      if (opts.path === `/statuses/${s.id}`) return Promise.resolve(s) as never;
      if (opts.path === `/yonder/statuses/${s.id}/thread_subscription`) {
        if (opts.method === "POST") {
          state = {
            ...state,
            following: true,
            in_timeline: true,
            notify: Boolean((opts.body as { notify?: boolean }).notify ?? true),
          };
        }
        return Promise.resolve(state) as never;
      }
      return Promise.resolve({}) as never;
    });

    const wrapper = await open();
    expect(wrapper.get("[data-testid='thread-follow']").text()).toContain(
      "Follow thread",
    );
    const follow = wrapper
      .findAll("button")
      .find((b) => b.text() === "Follow thread");
    await follow!.trigger("click");
    await flushPromises();
    expect(wrapper.text()).toContain("Following thread");
    const subscribe = wrapper
      .findAll("button")
      .find((b) => b.text() === "Subscribed");
    expect(subscribe).toBeTruthy();
    await subscribe!.trigger("click");
    await flushPromises();
    expect(state.notify).toBe(false);
    expect(
      wrapper
        .findAll("button")
        .some((b) => b.text() === "Subscribe to updates"),
    ).toBe(true);
  });

  it("surfaces a thread follow failure inline", async () => {
    const s = status();
    vi.mocked(getStatusContext).mockResolvedValue({
      ancestors: [],
      descendants: [],
    });
    vi.mocked(request).mockImplementation((opts) => {
      if (opts.path === `/statuses/${s.id}`) return Promise.resolve(s) as never;
      if (opts.path === `/yonder/statuses/${s.id}/thread_subscription`) {
        if (opts.method === "POST")
          return Promise.reject(new Error("follow failed")) as never;
        return Promise.resolve({
          root_id: s.id,
          following: false,
          in_timeline: false,
          notify: false,
        }) as never;
      }
      return Promise.resolve({}) as never;
    });

    const wrapper = await open();
    const follow = wrapper
      .findAll("button")
      .find((b) => b.text() === "Follow thread");
    await follow!.trigger("click");
    await flushPromises();

    expect(wrapper.get("[role='alert']").text()).toContain("follow failed");
    expect(
      wrapper.findAll("button").some((b) => b.text() === "Follow thread"),
    ).toBe(true);
  });

  it("ignores a stale subscription response after status navigation", async () => {
    const first = status({ id: "10" });
    const second = status({ id: "11" });
    const firstSubscription = deferred<{
      root_id: string;
      following: boolean;
      in_timeline: boolean;
      notify: boolean;
    }>();
    vi.mocked(getStatusContext).mockResolvedValue({
      ancestors: [],
      descendants: [],
    });
    vi.mocked(request).mockImplementation((opts) => {
      if (opts.path === "/statuses/10") return Promise.resolve(first) as never;
      if (opts.path === "/statuses/11") return Promise.resolve(second) as never;
      if (
        opts.path === "/yonder/statuses/10/thread_subscription" &&
        !opts.method
      )
        return firstSubscription.promise as never;
      if (
        opts.path === "/yonder/statuses/11/thread_subscription" &&
        !opts.method
      )
        return Promise.resolve({
          root_id: second.id,
          following: true,
          in_timeline: true,
          notify: true,
        }) as never;
      return Promise.resolve({}) as never;
    });

    const wrapper = await open("10");
    await wrapper.setProps({ id: "11" } as never);
    await flushPromises();
    expect(
      wrapper.findAll("button").some((b) => b.text() === "Following thread"),
    ).toBe(true);

    firstSubscription.resolve({
      root_id: first.id,
      following: false,
      in_timeline: false,
      notify: false,
    });
    await flushPromises();

    expect(
      wrapper.findAll("button").some((b) => b.text() === "Following thread"),
    ).toBe(true);
    expect(
      wrapper.findAll("button").some((b) => b.text() === "Follow thread"),
    ).toBe(false);
  });
});

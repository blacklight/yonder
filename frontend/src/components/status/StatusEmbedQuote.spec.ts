import { describe, expect, it, vi, beforeEach } from "vitest";
import { flushPromises } from "@vue/test-utils";
import { mountWith } from "@/test/render";
import StatusEmbedQuote from "./StatusEmbedQuote.vue";
import type { Account, Status } from "@/api/entities";

vi.mock("@/api/statuses", async (orig) => {
  const m = await orig<typeof import("@/api/statuses")>();
  return { ...m, getStatus: vi.fn() };
});

vi.mock("@/api/instance", async (orig) => {
  const m = await orig<typeof import("@/api/instance")>();
  return {
    ...m,
    getInstance: vi.fn().mockRejectedValue(new Error("no instance")),
  };
});

import { getStatus } from "@/api/statuses";

function account(over: Partial<Account> = {}): Account {
  return {
    id: "7",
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
    uri: "https://x.test/s/10",
    url: "https://x.test/@alice/10",
    account: account(),
    content: "<p>post</p>",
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

const quoting = (target: Status | null, extra: Partial<Status> = {}) =>
  status({
    quote_id: target?.id ?? "99",
    quote: { state: "accepted", quoted_status: target },
    ...extra,
  });

describe("StatusEmbedQuote", () => {
  beforeEach(() => {
    vi.mocked(getStatus).mockReset();
  });

  it("renders a materialized quoted status without fetching", async () => {
    const inner = status({ id: "9", content: "<p>the original</p>" });
    const { wrapper } = mountWith(StatusEmbedQuote, {
      props: { status: quoting(inner) },
    });
    await flushPromises();
    expect(getStatus).not.toHaveBeenCalled();
    expect(wrapper.text()).toContain("the original");
    expect(wrapper.text()).toContain("@alice");
  });

  it("fetches a depth-trimmed quote and nests its own quote", async () => {
    // A quotes B quotes C: B's entity (nested in A) carries quote_id
    // but no quoted_status; fetching B yields C materialized.
    const c = status({ id: "8", content: "<p>deepest</p>" });
    const b = status({
      id: "9",
      content:
        '<p>middle</p><p>RE: <a href="https://x.test/@alice/8">RE</a></p>',
      quote_id: "8",
      quote: { state: "accepted", quoted_status: c },
    });
    vi.mocked(getStatus).mockResolvedValue(b);
    const a = quoting(null, { quote_id: "9" });
    const { wrapper } = mountWith(StatusEmbedQuote, {
      props: { status: a },
    });
    await flushPromises();

    expect(getStatus).toHaveBeenCalledWith("9");
    expect(wrapper.text()).toContain("middle");
    expect(wrapper.text()).toContain("deepest");
    expect(wrapper.text()).not.toContain("RE");
    expect(wrapper.findAll("[data-testid='embed-quote']")).toHaveLength(2);
  });

  it("strips a leading Mastodon-style RE: paragraph without eating the body", async () => {
    // Mastodon 4.4+ leads with the RE: link; a body ending in links
    // (hashtags) must survive the strip.
    const inner = status({ id: "8", content: "<p>the original</p>" });
    const b = status({
      id: "9",
      content:
        '<p>RE: <a href="https://x.test/@alice/8"><span>https://x.test/@alice/8</span></a></p><p>real text here</p><p><a href="https://x.test/tags/tag">#<span>tag</span></a></p>',
      quote_id: "8",
      quote: { state: "accepted", quoted_status: inner },
    });
    const { wrapper } = mountWith(StatusEmbedQuote, {
      props: { status: quoting(b) },
    });
    await flushPromises();

    expect(wrapper.text()).toContain("real text here");
    expect(wrapper.text()).toContain("tag");
    expect(wrapper.text()).toContain("the original");
    expect(wrapper.text()).not.toContain("RE");
  });

  it("renders a quoted event without its fallback preamble", async () => {
    const inner = status({
      id: "9",
      content: "<p>When: soon</p><p>fallback description</p>",
      yonder: {
        event: {
          name: "Quoted event",
          content: "<p>Quoted details</p>",
          start_time: "2026-11-25T12:00:00+01:00",
          timezone: "Europe/Amsterdam",
          locations: [
            { type: "virtual", name: "Streaming", url: "https://stream.test" },
          ],
        },
      },
    });
    const { wrapper } = mountWith(StatusEmbedQuote, {
      props: { status: quoting(inner) },
    });
    await flushPromises();

    expect(wrapper.find("[data-testid='status-event']").exists()).toBe(true);
    expect(wrapper.text()).toContain("Quoted event");
    expect(wrapper.text()).toContain("Streaming");
    expect(wrapper.text()).toContain("Quoted details");
    expect(wrapper.text()).not.toContain("When: soon");
  });

  it("shows the unavailable card when the fetch fails", async () => {
    vi.mocked(getStatus).mockRejectedValue(new Error("404"));
    const { wrapper } = mountWith(StatusEmbedQuote, {
      props: { status: quoting(null) },
    });
    await flushPromises();
    expect(wrapper.text()).toContain("unavailable");
  });

  it("links pending remote quotes to their AP uri", async () => {
    const s = status({
      quote: { state: "pending", quoted_status: null },
      yonder: { quote: { id: null, uri: "https://remote.test/s/1" } },
    });
    const { wrapper } = mountWith(StatusEmbedQuote, {
      props: { status: s },
    });
    await flushPromises();
    const link = wrapper.get(".embed-quote--unavailable");
    expect(link.attributes("href")).toBe("https://remote.test/s/1");
  });

  it("renders no links for unsafe remote URLs", async () => {
    const inner = status({
      id: "9",
      url: "javascript:alert(1)",
      uri: "javascript:alert(2)",
      account: account({ url: "javascript:alert(3)" }),
    });
    const { wrapper } = mountWith(StatusEmbedQuote, {
      props: { status: quoting(inner) },
    });
    await flushPromises();

    expect(
      wrapper.get(".embed-quote__identity").attributes("href"),
    ).toBeUndefined();
    expect(
      wrapper.get(".embed-quote__date").attributes("href"),
    ).toBeUndefined();
  });

  it("does not window.open an unsafe permalink on card click", async () => {
    const open = vi
      .spyOn(window, "open")
      .mockImplementation(() => null as never);
    const inner = status({
      id: "9",
      url: "javascript:alert(1)",
      uri: "javascript:alert(2)",
    });
    const { wrapper } = mountWith(StatusEmbedQuote, {
      props: { status: quoting(inner) },
    });
    await flushPromises();
    await wrapper.get(".embed-quote").trigger("click");
    expect(open).not.toHaveBeenCalled();
    open.mockRestore();
  });

  it("does not link pending quotes with unsafe AP uris", async () => {
    const s = status({
      quote: { state: "pending", quoted_status: null },
      yonder: { quote: { id: null, uri: "javascript:alert(1)" } },
    });
    const { wrapper } = mountWith(StatusEmbedQuote, {
      props: { status: s },
    });
    await flushPromises();
    expect(wrapper.find("a.embed-quote--unavailable").exists()).toBe(false);
    expect(wrapper.text()).toContain("unavailable");
  });

  it("stops fetching at the depth cap", async () => {
    const { wrapper } = mountWith(StatusEmbedQuote, {
      props: { status: quoting(null), depth: 4 },
    });
    await flushPromises();
    expect(getStatus).not.toHaveBeenCalled();
    expect(wrapper.text()).toContain("unavailable");
  });

  it("keeps quoted CW media and link preview collapsed until expanded", async () => {
    const inner = status({
      id: "9",
      content: "<p>hidden post</p>",
      spoiler_text: "heads up",
      media_attachments: [
        {
          id: "m1",
          type: "image",
          url: "https://x.test/full.png",
          preview_url: "https://x.test/preview.png",
          remote_url: null,
          description: null,
          blurhash: null,
        },
      ],
      card: {
        url: "https://link.test/hidden",
        title: "Hidden link",
        description: "",
        image: null,
        type: "link",
      },
    });
    const { wrapper } = mountWith(StatusEmbedQuote, {
      props: { status: quoting(inner) },
    });

    expect(
      (wrapper.find(".embed-quote .cw__body").element as HTMLElement).style
        .display,
    ).toBe("none");
    expect(wrapper.find(".embed-quote .status-media img").exists()).toBe(true);
    expect(wrapper.find(".embed-quote .embed-card__preview").exists()).toBe(
      true,
    );
    await wrapper.get(".embed-quote .cw__toggle").trigger("click");
    await flushPromises();
    expect(
      (wrapper.find(".embed-quote .cw__body").element as HTMLElement).style
        .display,
    ).not.toBe("none");
  });
});

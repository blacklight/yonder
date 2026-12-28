import { describe, expect, it, vi, beforeEach } from "vitest";
import { flushPromises } from "@vue/test-utils";
import { mountWith } from "@/test/render";
import AdminRelaysPage from "./AdminRelaysPage.vue";

const pendingRelay = {
  id: "1",
  inbox_url: "https://relay.example/inbox",
  state: "pending",
  created_at: "2026-01-01T00:00:00Z",
  updated_at: "2026-01-01T00:00:00Z",
  follow_delivery: null,
};

function json(body: unknown) {
  return Promise.resolve(
    new Response(JSON.stringify(body), {
      status: 200,
      headers: { "Content-Type": "application/json" },
    }),
  );
}

describe("AdminRelaysPage", () => {
  beforeEach(() => vi.restoreAllMocks());

  it("lists relays with their state", async () => {
    vi.spyOn(globalThis, "fetch").mockImplementation(() =>
      json([pendingRelay]),
    );
    const { wrapper } = mountWith(AdminRelaysPage);
    await flushPromises();
    expect(wrapper.text()).toContain("relay.example/inbox");
    expect(wrapper.find(".relays__state").text()).toBe("Pending");
  });

  it("adds a relay and authorizes it", async () => {
    const fetchSpy = vi
      .spyOn(globalThis, "fetch")
      .mockImplementationOnce(() => json([]))
      .mockImplementationOnce(() => json(pendingRelay))
      .mockImplementationOnce(() =>
        json({ ...pendingRelay, state: "requested" }),
      );
    const { wrapper } = mountWith(AdminRelaysPage);
    await flushPromises();

    await wrapper.find("input").setValue("https://relay.example/inbox");
    await wrapper.get("form").trigger("submit");
    await flushPromises();
    const [, init] = fetchSpy.mock.calls[1] as [string, RequestInit];
    expect(init.method).toBe("POST");
    expect(JSON.parse(init.body as string)).toEqual({
      inbox_url: "https://relay.example/inbox",
    });

    await wrapper
      .findAll("button")
      .find((b) => b.text() === "Authorize")!
      .trigger("click");
    await flushPromises();
    const [url] = fetchSpy.mock.calls[2] as [string];
    expect(url).toContain("/admin/relays/1/authorize");
    // Authorize sends the Follow handshake — the relay is now
    // `requested` until its Accept arrives.
    expect(wrapper.find(".relays__state").text()).toBe("Requested");
  });

  it("renders the settled states", async () => {
    vi.spyOn(globalThis, "fetch").mockImplementation(() =>
      json([
        { ...pendingRelay, id: "2", state: "accepted" },
        { ...pendingRelay, id: "3", state: "rejected" },
      ]),
    );
    const { wrapper } = mountWith(AdminRelaysPage);
    await flushPromises();
    const states = wrapper.findAll(".relays__state");
    expect(states[0].text()).toBe("Accepted");
    expect(states[0].classes()).toContain("relays__state--accepted");
    expect(states[1].text()).toBe("Rejected");
    expect(states[1].classes()).toContain("relays__state--rejected");
    // A rejected relay can re-authorize (retry the handshake); an
    // accepted one has nothing to authorize.
    const authorizeButtons = wrapper
      .findAll("button")
      .filter((b) => b.text() === "Authorize");
    expect(authorizeButtons).toHaveLength(1);
  });

  it("shows the Follow's delivery status for a requested relay", async () => {
    vi.spyOn(globalThis, "fetch").mockImplementation(() =>
      json([
        {
          ...pendingRelay,
          id: "4",
          state: "requested",
          follow_delivery: {
            state: "failed",
            attempts: 1,
            next_attempt_at: null,
            last_error: "HTTP 403",
          },
        },
        {
          ...pendingRelay,
          id: "5",
          state: "requested",
          follow_delivery: {
            state: "pending",
            attempts: 2,
            next_attempt_at: "2026-01-01T01:00:00Z",
            last_error: null,
          },
        },
        {
          ...pendingRelay,
          id: "6",
          state: "requested",
          follow_delivery: {
            state: "sent",
            attempts: 1,
            next_attempt_at: null,
            last_error: null,
          },
        },
      ]),
    );
    const { wrapper } = mountWith(AdminRelaysPage);
    await flushPromises();
    const hints = wrapper.findAll(".relays__delivery");
    expect(hints).toHaveLength(3);
    expect(hints[0].text()).toBe("Follow delivery failed: HTTP 403");
    expect(hints[0].classes()).toContain("relays__delivery--failed");
    expect(hints[1].text()).toMatch(/retrying/);
    expect(hints[1].text()).toContain("2");
    expect(hints[2].text()).toMatch(/awaiting/);
  });
});

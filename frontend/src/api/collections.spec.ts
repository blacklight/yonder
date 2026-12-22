import { beforeEach, describe, expect, it, vi } from "vitest";
import {
  accountCollections,
  getRemoteCollection,
  listCollections,
  listRemoteCollectionStatuses,
} from "./collections";
import type { Collection } from "./entities";

function response(
  body: unknown,
  headers: Record<string, string> = {},
): Response {
  return new Response(JSON.stringify(body), { status: 200, headers });
}

describe("collections api", () => {
  beforeEach(() => vi.restoreAllMocks());

  it("listCollections follows every Link cursor", async () => {
    const first = [{ id: "30" }] as Collection[];
    const second = [{ id: "20" }] as Collection[];
    const spy = vi
      .spyOn(globalThis, "fetch")
      .mockImplementationOnce(() =>
        Promise.resolve(
          response(first, {
            link: '</api/v1/yonder/collections?max_id=30>; rel="next"',
          }),
        ),
      )
      .mockImplementationOnce(() => Promise.resolve(response(second)));

    const rows = await listCollections();
    expect(rows.map((row) => row.id)).toEqual(["30", "20"]);
    expect(spy).toHaveBeenCalledTimes(2);
    expect(spy.mock.calls[0][0]).toBe("/api/v1/yonder/collections");
    expect(spy.mock.calls[1][0]).toBe("/api/v1/yonder/collections?max_id=30");
  });

  it("accountCollections follows every Link cursor", async () => {
    const spy = vi
      .spyOn(globalThis, "fetch")
      .mockImplementationOnce(() =>
        Promise.resolve(
          response([{ id: "30" }], {
            link: '</api/v1/yonder/accounts/7/collections?max_id=30>; rel="next"',
          }),
        ),
      )
      .mockImplementationOnce(() => Promise.resolve(response([{ id: "20" }])));

    const rows = await accountCollections("7");
    expect(rows.map((row) => row.id)).toEqual(["30", "20"]);
    expect(spy.mock.calls[0][0]).toBe("/api/v1/yonder/accounts/7/collections");
    expect(spy.mock.calls[1][0]).toBe(
      "/api/v1/yonder/accounts/7/collections?max_id=30",
    );
  });

  it("remote detail helpers strip the remote entity discriminator", async () => {
    const spy = vi
      .spyOn(globalThis, "fetch")
      .mockImplementation(() => Promise.resolve(response({ id: "remote:9" })));
    await getRemoteCollection("remote:9");
    expect(spy.mock.calls[0][0]).toBe("/api/v1/yonder/remote-collections/9");

    vi.restoreAllMocks();
    const statusesSpy = vi
      .spyOn(globalThis, "fetch")
      .mockImplementation(() => Promise.resolve(response([])));
    await listRemoteCollectionStatuses("remote:9", { max_id: "44" });
    expect(statusesSpy.mock.calls[0][0]).toBe(
      "/api/v1/yonder/remote-collections/9/statuses?max_id=44",
    );
  });
});

import { requestWithResponse } from "./client";
import { paginated, type Page } from "./pagination";
import type { Account } from "./entities";

export interface DirectoryQuery {
  /** Restrict the listing to this instance's users. */
  local?: boolean;
  offset?: number;
  limit?: number;
}

/** `GET /api/v1/directory` — discoverable profiles, most-followed first. */
export async function listDirectory(
  query: DirectoryQuery = {},
): Promise<Page<Account>> {
  const { data, response } = await requestWithResponse<Account[]>({
    path: "/directory",
    query: {
      local: query.local || undefined,
      offset: query.offset,
      limit: query.limit,
    },
  });
  return paginated(response, data);
}

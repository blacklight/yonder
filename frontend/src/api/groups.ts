import { request, requestWithResponse } from "./client";
import { paginated, type Page } from "./pagination";
import type { Account, Status } from "./entities";

export type GroupScope = "all" | "local" | "subscribed" | "mine";
export type PostingPolicy = "anyone" | "members" | "moderators";
export type DownvotePolicy = "all" | "local" | "subscribed" | "disabled";

export interface GroupBody {
  username?: string;
  display_name?: string;
  /** Account bio (`note` on the wire). */
  note?: string;
  rules?: string;
  locked?: boolean;
  discoverable?: boolean;
  posting_policy?: PostingPolicy;
  downvote_policy?: DownvotePolicy;
}

/** Creation payload — `username` is the only required field. */
export interface GroupCreateBody extends GroupBody {
  username: string;
}

async function groupPage(
  path: string,
  query?: Record<string, string | number | boolean | undefined>,
): Promise<Page<Account>> {
  const { data, response } = await requestWithResponse<Account[]>({
    path,
    query,
  });
  return paginated(response, data);
}

/** `GET /api/v1/yonder/groups` — the communities directory. */
export function listGroups(
  query: {
    scope?: GroupScope;
    include_requested?: boolean;
    q?: string;
    max_id?: string;
    min_id?: string;
    limit?: number;
  } = {},
): Promise<Page<Account>> {
  return groupPage("/yonder/groups", query);
}

/** `POST /api/v1/yonder/groups` — create a local group. */
export function createGroup(body: GroupCreateBody): Promise<Account> {
  return request<Account>({ path: "/yonder/groups", method: "POST", body });
}

/** `GET /api/v1/yonder/groups/{id}` — public group read. */
export function getGroup(id: string): Promise<Account> {
  return request<Account>({ path: `/yonder/groups/${encodeURIComponent(id)}` });
}

/** `PATCH /api/v1/yonder/groups/{id}` — owner/moderator edit. */
export function updateGroup(id: string, body: GroupBody): Promise<Account> {
  return request<Account>({
    path: `/yonder/groups/${encodeURIComponent(id)}`,
    method: "PATCH",
    body,
  });
}

/** `POST /api/v1/yonder/groups/{id}/{avatar|header}` — owner image upload. */
export function uploadGroupImage(
  id: string,
  kind: "avatar" | "header",
  file: File,
): Promise<Account> {
  const form = new FormData();
  form.set(kind, file, file.name);
  return request<Account>({
    path: `/yonder/groups/${encodeURIComponent(id)}/${kind}`,
    method: "POST",
    body: form,
  });
}

export function listGroupModerators(id: string): Promise<Account[]> {
  return request<Account[]>({
    path: `/yonder/groups/${encodeURIComponent(id)}/moderators`,
  });
}

/** `POST …/moderators` with a known account id. */
export function addGroupModerator(
  id: string,
  accountId: string,
): Promise<{ ok: boolean; added: boolean }> {
  return request({
    path: `/yonder/groups/${encodeURIComponent(id)}/moderators`,
    method: "POST",
    body: { account_id: accountId },
  });
}

/** `POST …/moderators` with a free-text acct or actor URL the server
 * resolves (remote actors are fetched when the search gates hold). */
export function addGroupModeratorQuery(
  id: string,
  query: string,
): Promise<{ ok: boolean; added: boolean }> {
  return request({
    path: `/yonder/groups/${encodeURIComponent(id)}/moderators`,
    method: "POST",
    body: { query },
  });
}

/** `POST /yonder/groups/{id}/transfer` — admin ownership transfer. */
export function transferGroupOwnership(
  id: string,
  accountId: string,
): Promise<{ ok: boolean; transferred: boolean }> {
  return request({
    path: `/yonder/groups/${encodeURIComponent(id)}/transfer`,
    method: "POST",
    body: { account_id: accountId },
  });
}

export function removeGroupModerator(
  id: string,
  accountId: string,
): Promise<{ ok: boolean }> {
  return request({
    path: `/yonder/groups/${encodeURIComponent(id)}/moderators/${encodeURIComponent(accountId)}`,
    method: "DELETE",
  });
}

export async function groupFollowRequests(
  id: string,
  query?: { max_id?: string; limit?: number },
): Promise<Page<Account>> {
  return groupPage(
    `/yonder/groups/${encodeURIComponent(id)}/follow_requests`,
    query,
  );
}

function decideFollowRequest(
  id: string,
  accountId: string,
  action: "authorize" | "reject",
): Promise<{ ok: boolean }> {
  return request({
    path: `/yonder/groups/${encodeURIComponent(id)}/follow_requests/${encodeURIComponent(accountId)}/${action}`,
    method: "POST",
    body: {},
  });
}

export const authorizeGroupFollowRequest = (
  id: string,
  accountId: string,
): Promise<{ ok: boolean }> => decideFollowRequest(id, accountId, "authorize");
export const rejectGroupFollowRequest = (
  id: string,
  accountId: string,
): Promise<{ ok: boolean }> => decideFollowRequest(id, accountId, "reject");

/** `yonder.thread` subscription entity returned by the extension endpoints. */
export interface ThreadSubscription {
  root_id: string;
  following: boolean;
  in_timeline: boolean;
  notify: boolean;
  last_seen_status_id?: string | null;
}

/** `GET/POST/DELETE /api/v1/yonder/statuses/{id}/thread_subscription`. */
export function getThreadSubscription(id: string): Promise<ThreadSubscription> {
  return request<ThreadSubscription>({
    path: `/yonder/statuses/${encodeURIComponent(id)}/thread_subscription`,
  });
}

export function followThread(
  id: string,
  body: { in_timeline?: boolean; notify?: boolean } = {},
): Promise<ThreadSubscription> {
  return request<ThreadSubscription>({
    path: `/yonder/statuses/${encodeURIComponent(id)}/thread_subscription`,
    method: "POST",
    body,
  });
}

export function unfollowThread(id: string): Promise<ThreadSubscription> {
  return request<ThreadSubscription>({
    path: `/yonder/statuses/${encodeURIComponent(id)}/thread_subscription`,
    method: "DELETE",
  });
}

/** One row of `GET /api/v1/yonder/threads?scope=subscribed`. */
export interface SubscribedThread {
  root_id: string;
  in_timeline: boolean;
  notify: boolean;
  root: Status;
  group: Account | null;
  replies: Status[];
}

/** `GET /api/v1/yonder/threads?scope=subscribed` — followed threads. */
export async function subscribedThreads(query?: {
  max_id?: string;
  min_id?: string;
  limit?: number;
}): Promise<Page<SubscribedThread>> {
  const { data, response } = await requestWithResponse<SubscribedThread[]>({
    path: "/yonder/threads",
    query: { ...query, scope: "subscribed" },
  });
  return paginated(response, data);
}

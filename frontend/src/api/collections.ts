import { request, requestWithResponse } from "./client";
import { cursorMaxId, paginated, type Page } from "./pagination";
import type { Status } from "./entities";
import type {
  Collection,
  CollectionSubscription,
  CollectionVisibility,
} from "./entities";

export type CollectionBody = {
  title: string;
  description?: string | null;
  visibility: CollectionVisibility;
  sensitive?: boolean;
  curation?: "closed";
};

export type CollectionPatch = Partial<CollectionBody>;

function collectionPath(id: string): string {
  return `/yonder/collections/${encodeURIComponent(id)}`;
}

/** `GET /api/v1/yonder/collections` — mine, or subscriptions with `following`.
 * Follows the Link cursor so small accounts and heavily subscribed accounts
 * use the same complete list. */
export async function listCollections(
  following = false,
): Promise<Collection[]> {
  const out: Collection[] = [];
  let maxId: string | undefined;
  for (;;) {
    const { data, response } = await requestWithResponse<Collection[]>({
      path: "/yonder/collections",
      query: {
        ...(following ? { following: true } : {}),
        ...(maxId ? { max_id: maxId } : {}),
      },
    });
    out.push(...data);
    const page = paginated(response, data);
    const next = cursorMaxId(page.next);
    if (!next || next === maxId || data.length === 0) return out;
    maxId = next;
  }
}

/** `POST /api/v1/yonder/collections`. */
export function createCollection(body: CollectionBody): Promise<Collection> {
  return request<Collection>({
    path: "/yonder/collections",
    method: "POST",
    body,
  });
}

/** `GET /api/v1/yonder/collections/{id}`. */
export function getCollection(id: string): Promise<Collection> {
  return request<Collection>({ path: collectionPath(id) });
}

/** `PUT /api/v1/yonder/collections/{id}`. */
export function updateCollection(
  id: string,
  body: CollectionPatch,
): Promise<Collection> {
  return request<Collection>({ path: collectionPath(id), method: "PUT", body });
}

/** `DELETE /api/v1/yonder/collections/{id}`. */
export function deleteCollection(id: string): Promise<unknown> {
  return request<unknown>({ path: collectionPath(id), method: "DELETE" });
}

/** `GET /api/v1/yonder/collections/{id}/statuses` — cursor-paged statuses. */
export async function listCollectionStatuses(
  id: string,
  query?: {
    max_id?: string;
    min_id?: string;
    since_id?: string;
    limit?: number;
  },
): Promise<Page<Status>> {
  const { data, response } = await requestWithResponse<Status[]>({
    path: `${collectionPath(id)}/statuses`,
    query,
  });
  return paginated(response, data);
}

/** `POST /api/v1/yonder/collections/{id}/statuses/{status_id}`. */
export function addCollectionStatus(
  id: string,
  statusId: string,
): Promise<unknown> {
  return request<unknown>({
    path: `${collectionPath(id)}/statuses/${encodeURIComponent(statusId)}`,
    method: "POST",
    body: {},
  });
}

/** `DELETE /api/v1/yonder/collections/{id}/statuses/{status_id}`. */
export function removeCollectionStatus(
  id: string,
  statusId: string,
): Promise<unknown> {
  return request<unknown>({
    path: `${collectionPath(id)}/statuses/${encodeURIComponent(statusId)}`,
    method: "DELETE",
  });
}

/** `GET /api/v1/yonder/statuses/{id}/collections` — caller's collections containing it. */
export function statusCollections(statusId: string): Promise<Collection[]> {
  return request<Collection[]>({
    path: `/yonder/statuses/${encodeURIComponent(statusId)}/collections`,
  });
}

/** `POST /api/v1/yonder/collections/{id}/follow` — Tier A subscription. */
export function followCollection(id: string): Promise<unknown> {
  return request<unknown>({
    path: `${collectionPath(id)}/follow`,
    method: "POST",
    body: {},
  });
}

/** `DELETE /api/v1/yonder/collections/{id}/follow`. */
export function unfollowCollection(id: string): Promise<unknown> {
  return request<unknown>({
    path: `${collectionPath(id)}/follow`,
    method: "DELETE",
  });
}

/** `POST /api/v1/yonder/collections/{id}/owner-follow` — Tier B subscription. */
export function ownerFollowCollection(id: string): Promise<unknown> {
  return request<unknown>({
    path: `${collectionPath(id)}/owner-follow`,
    method: "POST",
    body: {},
  });
}

/** `DELETE /api/v1/yonder/collections/{id}/owner-follow`. */
export function ownerUnfollowCollection(id: string): Promise<unknown> {
  return request<unknown>({
    path: `${collectionPath(id)}/owner-follow`,
    method: "DELETE",
  });
}

function remoteCollectionPath(id: string): string {
  const cacheId = id.startsWith("remote:") ? id.slice("remote:".length) : id;
  return `/yonder/remote-collections/${encodeURIComponent(cacheId)}`;
}

/** `GET /api/v1/yonder/remote-collections/{id}` — accepts the entity's
 * `remote:<cache-id>` discriminator or the bare cache id. */
export function getRemoteCollection(id: string): Promise<Collection> {
  return request<Collection>({ path: remoteCollectionPath(id) });
}

/** `GET /api/v1/yonder/remote-collections/{id}/statuses`. */
export async function listRemoteCollectionStatuses(
  id: string,
  query?: {
    max_id?: string;
    min_id?: string;
    since_id?: string;
    limit?: number;
  },
): Promise<Page<Status>> {
  const { data, response } = await requestWithResponse<Status[]>({
    path: `${remoteCollectionPath(id)}/statuses`,
    query,
  });
  return paginated(response, data);
}

/** `POST /api/v1/yonder/remote-collections/follow` — follow by URI. */
export function followRemoteCollection(
  uri: string,
  transport: CollectionSubscription,
): Promise<Collection> {
  return request<Collection>({
    path: "/yonder/remote-collections/follow",
    method: "POST",
    body: { uri, transport },
  });
}

/** `DELETE /api/v1/yonder/remote-collections/follow` — unsubscribe by URI. */
export function unfollowRemoteCollection(
  uri: string,
  transport: CollectionSubscription,
): Promise<unknown> {
  return request<unknown>({
    path: "/yonder/remote-collections/follow",
    method: "DELETE",
    body: { uri, transport },
  });
}

/** `POST /api/v1/yonder/remote-collections/refresh`. */
export function refreshRemoteCollection(uri: string): Promise<Collection> {
  return request<Collection>({
    path: "/yonder/remote-collections/refresh",
    method: "POST",
    body: { uri },
  });
}

/** `GET /api/v1/yonder/accounts/{id}/collections` — all visible profile
 * collections, following every Link cursor. */
export async function accountCollections(
  accountId: string,
): Promise<Collection[]> {
  const out: Collection[] = [];
  let maxId: string | undefined;
  for (;;) {
    const { data, response } = await requestWithResponse<Collection[]>({
      path: `/yonder/accounts/${encodeURIComponent(accountId)}/collections`,
      query: maxId ? { max_id: maxId } : {},
    });
    out.push(...data);
    const page = paginated(response, data);
    const next = cursorMaxId(page.next);
    if (!next || next === maxId || data.length === 0) return out;
    maxId = next;
  }
}

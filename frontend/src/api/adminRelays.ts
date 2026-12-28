import { request } from "./client";

/**
 * `Admin::Relay` — federation relay (epic 22, FEP-ae0c). New relays
 * start `pending`; authorizing sends the Follow handshake from the
 * instance actor and moves the relay to `requested`. The relay's
 * `Accept` moves it to `accepted` (public-post fan-out starts), its
 * `Reject` to `rejected`.
 *
 * `follow_delivery` mirrors the delivery-ledger row of the in-flight
 * Follow — transport state, orthogonal to the relay's protocol state:
 * a `requested` relay can be queued, retrying, or permanently refused.
 * Null when there is no Follow or no ledger row yet.
 */
export interface AdminRelayFollowDelivery {
  state: "pending" | "sent" | "failed" | string;
  attempts: number;
  next_attempt_at: string | null;
  last_error: string | null;
}

export interface AdminRelay {
  id: string;
  inbox_url: string;
  state: "pending" | "requested" | "accepted" | "rejected" | string;
  created_at: string;
  updated_at: string;
  follow_delivery: AdminRelayFollowDelivery | null;
}

const path = (id: string | number) =>
  `/admin/relays/${encodeURIComponent(String(id))}`;

export function listRelays(): Promise<AdminRelay[]> {
  return request({ path: "/admin/relays" });
}

export function addRelay(inbox_url: string): Promise<AdminRelay> {
  return request({
    path: "/admin/relays",
    method: "POST",
    body: { inbox_url },
  });
}

export function authorizeRelay(id: string | number): Promise<AdminRelay> {
  return request({ path: `${path(id)}/authorize`, method: "POST", body: {} });
}

export function deleteRelay(id: string | number): Promise<object> {
  return request({ path: path(id), method: "DELETE" });
}

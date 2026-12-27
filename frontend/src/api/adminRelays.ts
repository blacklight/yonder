import { request } from "./client";

/**
 * `Admin::Relay` — federation relay (epic 22, FEP-ae0c). New relays
 * start `pending`; authorizing sends the Follow handshake from the
 * instance actor and moves the relay to `requested`. The relay's
 * `Accept` moves it to `accepted` (public-post fan-out starts), its
 * `Reject` to `rejected`.
 */
export interface AdminRelay {
  id: string;
  inbox_url: string;
  state: "pending" | "requested" | "accepted" | "rejected" | string;
  created_at: string;
  updated_at: string;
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

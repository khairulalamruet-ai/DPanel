import { apiFetch } from "@builtpanel/api";

/** `StudioLink`. */
export interface StudioLink {
  url: string;
  expires_at: string;
}

/**
 * Opens the database studio (Tabularis) in a new tab through its one-time sign-in link. The tab
 * is opened at once (a browser allows a new tab only right after a click) and sent to the link
 * when the panel has it; on an error it is closed again and the error is thrown.
 */
export async function openTabularis(endpoint: string): Promise<void> {
  const tab = window.open("about:blank", "_blank");
  try {
    const link = await apiFetch<StudioLink>(endpoint, { method: "POST" });
    if (tab) {
      tab.opener = null;
      tab.location.href = link.url;
    } else {
      window.location.assign(link.url);
    }
  } catch (err) {
    tab?.close();
    throw err;
  }
}

export const CLIENT_STUDIO_LINK = "/api/v1/client/databases/studio-link";
export const adminStudioLink = (databaseId: string) =>
  `/api/v1/admin/databases/${encodeURIComponent(databaseId)}/studio-link`;

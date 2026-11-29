import React from "react";
import { describe, it, expect, vi, beforeEach } from "vitest";
import { render, screen, fireEvent, waitFor } from "@testing-library/react";
import { UpdateBanner } from "./UpdateBanner";

let answer: () => unknown;

vi.mock("@builtpanel/api", () => ({
  apiFetch: async () => answer(),
}));

const status = (extra: Record<string, unknown>) => ({
  current_version: "0.1.21",
  channel: "stable",
  can_rollback: false,
  can_apply: true,
  auto: { enabled: false, delay_days: 0, hour_utc: 3 },
  history: [],
  available_update: null,
  run: null,
  ...extra,
});

describe("UpdateBanner", () => {
  beforeEach(() => {
    answer = () => status({});
  });

  it("says nothing when the panel is up to date", async () => {
    const { container } = render(<UpdateBanner onOpen={() => {}} />);
    await waitFor(() => expect(container).toBeEmptyDOMElement());
  });

  it("tells about a newer release and opens the update page", async () => {
    answer = () =>
      status({
        available_update: {
          version: "0.1.23",
          release_date: "2026-11-29",
          channel: "stable",
          ed25519_signature: "",
          key_id: "release-1",
          checksum_sha256: "",
          changelog: [],
          required_migrations: [],
          can_rollback: false,
        },
      });
    const onOpen = vi.fn();
    render(<UpdateBanner onOpen={onOpen} />);
    await waitFor(() => expect(screen.getByTestId("update-banner")).toHaveTextContent("0.1.23"));
    expect(screen.getByTestId("update-banner")).toHaveTextContent("0.1.21");
    fireEvent.click(screen.getByTestId("update-banner-open"));
    expect(onOpen).toHaveBeenCalledWith("/update");
    fireEvent.click(screen.getByRole("button", { name: /hide/i }));
    expect(screen.queryByTestId("update-banner")).toBeNull();
  });

  it("shows an update that runs, without the button", async () => {
    answer = () =>
      status({
        run: {
          state: "running",
          step: "downloading",
          version: "0.1.23",
          from_version: "0.1.21",
          message: "",
          updated_at: "2026-11-29T10:00:00Z",
        },
      });
    render(<UpdateBanner onOpen={() => {}} />);
    await waitFor(() => expect(screen.getByTestId("update-banner")).toHaveTextContent("0.1.23"));
    expect(screen.queryByTestId("update-banner-open")).toBeNull();
  });

  it("stays hidden when the status cannot be read", async () => {
    answer = () => {
      throw new Error("permission_denied");
    };
    const { container } = render(<UpdateBanner onOpen={() => {}} />);
    await waitFor(() => expect(container).toBeEmptyDOMElement());
  });
});

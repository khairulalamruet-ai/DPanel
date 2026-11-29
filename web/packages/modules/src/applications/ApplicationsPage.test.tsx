import React from "react";
import { describe, it, expect, vi, beforeEach } from "vitest";
import { render, screen, fireEvent, waitFor } from "@testing-library/react";
import { ToastProvider } from "@builtpanel/ui";
import { ApplicationsPage, parseEnv } from "./ApplicationsPage";

const calls: { url: string; method?: string; body?: any }[] = [];

vi.mock("@builtpanel/api", () => ({
  apiFetch: async (url: string, opts?: any) => {
    calls.push({ url, method: opts?.method, body: opts?.body ? JSON.parse(opts.body) : undefined });
    if (url === "/api/v1/client/runtime-apps/runtimes") return { node: ["24"], python: ["3.14"], rust: ["1.100", "1.99"], go: ["1.27"], java: ["25", "21"], ruby: ["4.0"], perl: ["5.44"], dotnet: ["11.0", "10.0"], erlang: ["29"] };
    if (url === "/api/v1/client/runtime-apps" && !opts?.method) {
      return {
        items: [
          { id: "a1", name: "api", kind: "node", version: "24", dir: "api", start_command: "node server.js", install: true, port: 3000, memory_mb: 256, env_names: [], status: "ready" },
          { id: "c1", name: "redis", kind: "container", version: "0", dir: "", start_command: "", install: false, port: 6379, memory_mb: 256, env_names: [], status: "ready" },
        ],
        limit: 3,
      };
    }
    return {};
  },
}));

const renderPage = () =>
  render(
    <ToastProvider>
      <ApplicationsPage />
    </ToastProvider>,
  );

describe("Applications (customer)", () => {
  beforeEach(() => {
    calls.length = 0;
  });

  it("lists the account's own applications, not the marketplace containers", async () => {
    renderPage();
    await waitFor(() => expect(screen.getByTestId("runtime-app-api")).toHaveTextContent("Node.js 24"));
    expect(screen.queryByTestId("runtime-app-redis")).toBeNull();
  });

  it("makes a Rust application with its build and start command", async () => {
    renderPage();
    await waitFor(() => expect(screen.getByTestId("runtime-app-api")).toBeInTheDocument());
    fireEvent.click(screen.getByTestId("app-new"));
    fireEvent.change(screen.getByTestId("app-name"), { target: { value: "hello" } });
    fireEvent.change(screen.getByTestId("app-kind"), { target: { value: "rust" } });
    expect(screen.getByTestId("app-start")).toHaveValue("./target/release/myapp");
    fireEvent.change(screen.getByTestId("app-version"), { target: { value: "1.99" } });
    fireEvent.change(screen.getByTestId("app-start"), { target: { value: "./target/release/hello" } });
    fireEvent.click(screen.getByTestId("app-save"));
    await waitFor(() => expect(calls.some((c) => c.method === "POST")).toBe(true));
    const post = calls.find((c) => c.method === "POST")!;
    expect(post.url).toBe("/api/v1/client/runtime-apps");
    expect(post.body).toMatchObject({ name: "hello", kind: "rust", version: "1.99", start_command: "./target/release/hello", install: true });
  });

  it("offers Go, Java, Ruby, Perl, .NET and Erlang with their own start commands", async () => {
    renderPage();
    await waitFor(() => expect(screen.getByTestId("runtime-app-api")).toBeInTheDocument());
    fireEvent.click(screen.getByTestId("app-new"));
    fireEvent.change(screen.getByTestId("app-kind"), { target: { value: "java" } });
    expect(screen.getByTestId("app-start")).toHaveValue("java -jar target/myapp.jar");
    await waitFor(() => expect(screen.getByTestId("app-version")).toHaveTextContent("Java 21"));
    for (const [kind, start] of [
      ["go", "./bin/myapp"],
      ["ruby", "bundle exec puma -b tcp://0.0.0.0:$PORT"],
      ["perl", "plackup -p $PORT app.psgi"],
      ["dotnet", "dotnet out/MyApp.dll"],
      ["erlang", "_build/prod/rel/myapp/bin/myapp foreground"],
    ]) {
      fireEvent.change(screen.getByTestId("app-kind"), { target: { value: kind } });
      expect(screen.getByTestId("app-start")).toHaveValue(start);
    }
  });

  it("reads NAME=value lines", () => {
    expect(parseEnv("A=1\n# note\nB=x=y\n")).toEqual({ env: { A: "1", B: "x=y" } });
    expect(parseEnv("oops").error).toContain("oops");
  });
});

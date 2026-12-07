import { describe, it, expect, beforeEach, afterEach, vi } from "vitest";
import { fireEvent, render, within } from "@testing-library/svelte";
import App from "./App.svelte";
import { MockResizeObserver } from "$lib/ui/hooks/__fixtures__/resize-observer-mock";

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((r) => {
    resolve = r;
  });
  return { promise, resolve };
}

function json(body: unknown): Response {
  return new Response(JSON.stringify(body), { status: 200 });
}

const webSocket = vi.fn();

beforeEach(() => {
  webSocket.mockClear();
  vi.stubGlobal("ResizeObserver", MockResizeObserver);
  vi.stubGlobal("WebSocket", webSocket);
  vi.stubGlobal("scrollTo", vi.fn());
});

afterEach(() => {
  vi.unstubAllGlobals();
});

/** A fetch whose `/navigation` and `/config` responses the test releases by hand;
 *  page fetches never settle. */
function controlledFetch() {
  const navigation = deferred<Response>();
  const config = deferred<Response>();
  const fetchFn = vi.fn((url: string) => {
    if (url.includes("/navigation")) return navigation.promise;
    if (url.endsWith("/config")) return config.promise;
    return new Promise<Response>(() => {});
  });
  return { fetchFn, navigation, config };
}

function installLiveReloadSocket() {
  const socket = { onmessage: vi.fn<(event: MessageEvent<string>) => void>(), close: vi.fn() };
  vi.stubGlobal("WebSocket", function MockWebSocket() {
    return socket;
  });
  return socket;
}

const flush = () => new Promise((r) => setTimeout(r, 0));

const rootSection = { kind: "section", namespace: "default", name: "root" };
const billingSection = { kind: "domain", namespace: "default", name: "billing" };

function navTree(scope: typeof rootSection, path: string) {
  const ref = `${scope.kind}:${scope.namespace}/${scope.name}`;
  return {
    items: [],
    scope: { path, title: scope.name, section: scope },
    sectionAncestry: { [ref]: [{ sectionRef: ref, subpath: "" }] },
  };
}

function pageResponse(path: string, sectionRef: string) {
  return {
    meta: {
      title: "T",
      path: `/${path}`,
      sectionRef,
      subpath: path,
      documentId: `${sectionRef}#${path}`,
    },
    breadcrumbs: [],
    toc: [],
    content: "<p>body</p>",
    sectionAncestry: { [sectionRef]: [{ sectionRef, subpath: "" }] },
  };
}

/** A fetch serving one page plus root and billing navigation; the test
 *  releases the first navigation and page responses by hand to pick which
 *  lands first. */
function startupFetch(pageSectionRef: string) {
  const firstNavigation = deferred<void>();
  const page = deferred<void>();
  const navigationUrls: string[] = [];
  const fetchFn = vi.fn(async (url: string) => {
    if (url.includes("/navigation")) {
      navigationUrls.push(url);
      if (navigationUrls.length === 1) await firstNavigation.promise;
      return url.includes("sectionRef=")
        ? json(navTree(billingSection, "/domains/billing"))
        : json(navTree(rootSection, "/"));
    }
    if (url.includes("/pages/")) {
      await page.promise;
      return json(pageResponse(url.split("/pages/")[1] ?? "", pageSectionRef));
    }
    if (url.includes("/comments")) return json([]);
    return json({ liveReloadEnabled: false });
  });
  return { fetchFn, firstNavigation, page, navigationUrls };
}

function visit(path: string) {
  window.history.replaceState(null, "", path);
}

describe("App startup requests", () => {
  afterEach(() => visit("/"));

  it.each([
    ["root page, navigation first", "/", "navigation"],
    ["root page, page first", "/", "page"],
    ["nested page in the root section, page first", "/guide/start", "page"],
  ] as const)("fetches navigation once: %s", async (_, path, first) => {
    visit(path);
    const { fetchFn, firstNavigation, page, navigationUrls } = startupFetch("section:default/root");
    render(App, { fetchFn: fetchFn as typeof fetch });

    const [a, b] = first === "page" ? [page, firstNavigation] : [firstNavigation, page];
    a.resolve();
    await flush();
    b.resolve();
    await vi.waitFor(() => expect(fetchFn).toHaveBeenCalledWith("/_api/config"));
    await flush();
    await flush();

    expect(navigationUrls).toEqual(["/_api/navigation"]);
  });

  it("loads the page's own section when it differs from the root", async () => {
    visit("/domains/billing/guide");
    const { fetchFn, firstNavigation, page, navigationUrls } =
      startupFetch("domain:default/billing");
    render(App, { fetchFn: fetchFn as typeof fetch });

    firstNavigation.resolve();
    page.resolve();
    await vi.waitFor(() => expect(navigationUrls).toHaveLength(2));

    expect(navigationUrls[1]).toBe("/_api/navigation?sectionRef=domain%3Adefault%2Fbilling");
  });

  it("fetches config without waiting for navigation", async () => {
    const { fetchFn } = controlledFetch();
    render(App, { fetchFn: fetchFn as typeof fetch });

    await vi.waitFor(() => expect(fetchFn).toHaveBeenCalledWith("/_api/config"));
  });

  it("reports an unknown embedded scope without loading root content", async () => {
    const { fetchFn, navigation } = controlledFetch();
    const { findByRole } = render(App, {
      fetchFn: fetchFn as typeof fetch,
      embedded: true,
      basePath: "/catalog/demo/docs",
      sectionRef: "domain:default/missing",
    });

    navigation.resolve(new Response(null, { status: 404 }));

    expect((await findByRole("alert")).textContent).toContain(
      "Section not found: domain:default/missing",
    );
    expect(fetchFn.mock.calls).toEqual([
      ["/_api/navigation?sectionRef=domain%3Adefault%2Fmissing", expect.anything()],
    ]);
  });

  it("recovers root navigation without a homepage after live reload removes the open section", async () => {
    visit("/domains/billing/guide");
    const socket = installLiveReloadSocket();
    const billingRef = "domain:default/billing";
    const sectionNavigation = deferred<Response>();
    let removed = false;
    const fetchFn = vi.fn<typeof fetch>(async (url) => {
      const { pathname, searchParams } = new URL(
        url instanceof Request ? url.url : url,
        window.location.origin,
      );
      switch (pathname) {
        case "/_api/config":
          return json({ liveReloadEnabled: true });
        case "/_api/navigation":
          if (searchParams.get("sectionRef") === billingRef) {
            return removed ? new Response(null, { status: 404 }) : sectionNavigation.promise;
          }
          return json({
            ...navTree(rootSection, "/"),
            items: [{ path: "/surviving", title: "Surviving page" }],
          });
        case "/_api/pages/domains/billing/guide":
          return removed
            ? new Response(null, { status: 404 })
            : json(pageResponse("domains/billing/guide", billingRef));
        case "/_api/pages/":
          return new Response(null, { status: 404 });
        default:
          return json([]);
      }
    });
    const { findByText, findByRole, getByRole } = render(App, { fetchFn });

    await findByText("body");
    await vi.waitFor(() =>
      expect(fetchFn).toHaveBeenCalledWith(
        "/_api/navigation?sectionRef=domain%3Adefault%2Fbilling",
        expect.anything(),
      ),
    );
    removed = true;
    socket.onmessage(new MessageEvent("message", { data: JSON.stringify({ type: "structure" }) }));

    const main = within(getByRole("main"));
    expect((await main.findByRole("alert")).textContent).toContain("Section not found");
    expect(fetchFn).not.toHaveBeenCalledWith("/_api/pages/", expect.anything());
    sectionNavigation.resolve(json(navTree(billingSection, "/domains/billing")));

    await fireEvent.click(main.getByRole("button", { name: "Go to site home" }));
    await main.findByText("Page not found");
    await findByRole("link", { name: "Surviving page" });
    expect(window.location.pathname).toBe("/");
    expect(fetchFn).toHaveBeenCalledWith(
      "/_api/navigation",
      expect.objectContaining({ cache: "no-store" }),
    );
  });

  it("keeps the mobile drawer closed when recovering at the same homepage URL", async () => {
    visit("/");
    const socket = installLiveReloadSocket();
    let removed = false;
    const fetchFn = vi.fn<typeof fetch>(async (url) => {
      const { pathname, searchParams } = new URL(
        url instanceof Request ? url.url : url,
        window.location.origin,
      );
      switch (pathname) {
        case "/_api/config":
          return json({ liveReloadEnabled: true });
        case "/_api/navigation":
          if (removed && searchParams.has("sectionRef")) return new Response(null, { status: 404 });
          return json({
            ...navTree(removed ? rootSection : billingSection, "/"),
            items: [{ path: "/surviving", title: "Surviving page" }],
          });
        case "/_api/pages/":
          return removed
            ? new Response(null, { status: 404 })
            : json(pageResponse("", "domain:default/billing"));
        default:
          return json([]);
      }
    });
    const { findByText, findByRole, getByRole, queryByRole } = render(App, { fetchFn });

    await findByText("body");
    await fireEvent.click(await findByRole("button", { name: "Open menu" }));
    expect(getByRole("dialog", { name: "Mobile navigation" })).toBeDefined();

    removed = true;
    socket.onmessage(new MessageEvent("message", { data: JSON.stringify({ type: "structure" }) }));
    const main = within(getByRole("main"));
    await fireEvent.click(await main.findByRole("button", { name: "Go to site home" }));
    await main.findByText("Page not found");
    await findByRole("link", { name: "Surviving page" });

    expect(queryByRole("dialog", { name: "Mobile navigation" })).toBeNull();
  });

  it("skips config when embedded", async () => {
    const { fetchFn, firstNavigation, page } = startupFetch("section:default/root");
    const { findByText } = render(App, { fetchFn: fetchFn as typeof fetch, embedded: true });

    firstNavigation.resolve();
    page.resolve();
    await findByText("body");

    expect(fetchFn).not.toHaveBeenCalledWith("/_api/config");
  });
});

describe("App comments", () => {
  it.each([
    [false, 1],
    [true, 0],
  ])("with embedded=%s and no host client, fetches comments %i times", async (embedded, n) => {
    const { fetchFn, firstNavigation, page } = startupFetch("section:default/root");
    const { findByText } = render(App, { fetchFn: fetchFn as typeof fetch, embedded });

    firstNavigation.resolve();
    page.resolve();
    await findByText("body");
    await flush();

    const commentFetches = fetchFn.mock.calls.filter(([url]) => url.includes("/comments"));
    expect(commentFetches).toHaveLength(n);
  });

  it.each([
    [false, 1],
    [true, 0],
  ])(
    "with embedded=%s and no host client, a selection offers %i Add comment buttons",
    async (embedded, n) => {
      // jsdom has no Range layout.
      Range.prototype.getBoundingClientRect = () => new DOMRect();
      const { fetchFn, firstNavigation, page } = startupFetch("section:default/root");
      const { findByText, queryAllByLabelText } = render(App, {
        fetchFn: fetchFn as typeof fetch,
        embedded,
      });

      firstNavigation.resolve();
      page.resolve();
      const body = await findByText("body");
      const range = document.createRange();
      range.selectNodeContents(body);
      window.getSelection()!.addRange(range);
      document.dispatchEvent(new MouseEvent("mouseup"));
      await flush();

      expect(queryAllByLabelText("Add comment")).toHaveLength(n);
    },
  );
});

describe("App goto", () => {
  it("takes the host's location under basePath, and does not report it back", async () => {
    const { fetchFn, navigation } = controlledFetch();
    const onNavigate = vi.fn();
    const { component } = render(App, {
      fetchFn: fetchFn as typeof fetch,
      embedded: true,
      basePath: "/catalog/billing/docs",
      location: "/catalog/billing/docs?tab=x",
      sectionRef: "domain:default/billing",
      onNavigate,
    });
    const app: { goto: (location: string) => void } = component;

    navigation.resolve(json(navTree(billingSection, "/domains/billing")));
    await vi.waitFor(() =>
      expect(fetchFn).toHaveBeenCalledWith("/_api/pages/domains/billing", expect.anything()),
    );
    app.goto("/catalog/billing/docs/c%23/100%25#intro");

    await vi.waitFor(() =>
      expect(fetchFn).toHaveBeenCalledWith(
        "/_api/pages/domains/billing/c%23/100%25",
        expect.anything(),
      ),
    );
    expect(onNavigate).not.toHaveBeenCalled();
  });
});

describe("App document title", () => {
  afterEach(() => {
    document.title = "";
  });

  it.each([
    [false, "T - RW"],
    [true, "Host"],
  ])("with embedded=%s, a loaded page leaves the title %j", async (embedded, title) => {
    document.title = "Host";
    const { fetchFn, firstNavigation, page } = startupFetch("section:default/root");
    const { findByText } = render(App, { fetchFn: fetchFn as typeof fetch, embedded });

    firstNavigation.resolve();
    page.resolve();
    await findByText("body");

    expect(document.title).toBe(title);
  });
});

describe("App init after unmount", () => {
  it("does not open a live-reload socket when config arrives after unmount", async () => {
    const { fetchFn, navigation, config } = controlledFetch();
    const { unmount } = render(App, { fetchFn: fetchFn as typeof fetch });

    navigation.resolve(json(navTree(rootSection, "/")));
    await vi.waitFor(() => expect(fetchFn).toHaveBeenCalledWith("/_api/config"));

    unmount();
    config.resolve(json({ liveReloadEnabled: true }));
    await flush();

    expect(webSocket).not.toHaveBeenCalled();
  });
});

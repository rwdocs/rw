import type { ConfigResponse, NavigationTree, PageResponse } from "../types";
import { encodePath } from "../lib/encodePath";
import { readJson } from "./json";

interface FetchOptions {
  bypassCache?: boolean;
  signal?: AbortSignal;
}

function buildRequestInit(options?: FetchOptions): RequestInit {
  const init: RequestInit = {};
  if (options?.bypassCache) {
    init.cache = "no-store";
  }
  if (options?.signal) {
    init.signal = options.signal;
  }
  return init;
}

export class NotFoundError extends Error {
  constructor(path: string) {
    super(`Page not found: ${path}`);
    this.name = "NotFoundError";
  }
}

export class SectionNotFoundError extends Error {
  constructor(sectionRef: string) {
    super(`Section not found: ${sectionRef || '""'}`);
    this.name = "SectionNotFoundError";
  }
}

interface FetchNavigationOptions extends FetchOptions {
  /** Section ref string (e.g., "domain:default/billing") to load navigation for a specific section. */
  sectionRef?: string;
}

export interface ApiClient {
  fetchConfig(): Promise<ConfigResponse>;
  /** `path` is decoded and starts with `/`, as `Router.path` holds it. */
  fetchPage(path: string, options?: FetchOptions): Promise<PageResponse>;
  fetchNavigation(options?: FetchNavigationOptions): Promise<NavigationTree>;
}

/** How page HTML shows or links a project file: under `rw serve`'s API, whatever the host. */
const SERVED_FILE = /<(img src|a href)="\/_api\/files\//g;

export function createApiClient(apiBase: string, fetchFn: typeof fetch = fetch): ApiClient {
  const base = apiBase.replace(/\/+$/, "");
  const hostFiles = `${base.replaceAll("&", "&amp;").replaceAll('"', "&quot;")}/files/`;

  return {
    async fetchNavigation(options?: FetchNavigationOptions): Promise<NavigationTree> {
      const params = new URLSearchParams();
      const sectionRef = options?.sectionRef;
      if (sectionRef !== undefined) {
        params.set("sectionRef", sectionRef);
      }
      const query = params.toString();
      const url = query ? `${base}/navigation?${query}` : `${base}/navigation`;
      const response = await fetchFn(url, buildRequestInit(options));
      if (response.status === 404 && sectionRef !== undefined) {
        throw new SectionNotFoundError(sectionRef);
      }
      return readJson<NavigationTree>(response, "Failed to fetch navigation");
    },

    async fetchPage(path: string, options?: FetchOptions): Promise<PageResponse> {
      const response = await fetchFn(`${base}/pages${encodePath(path)}`, buildRequestInit(options));
      if (response.status === 404) {
        throw new NotFoundError(path);
      }
      const page = await readJson<PageResponse>(response, "Failed to fetch page");
      // Before the page reaches the DOM, which would request the old URL first.
      page.content = page.content.replaceAll(SERVED_FILE, (_, attr) => `<${attr}="${hostFiles}`);
      return page;
    },

    async fetchConfig(): Promise<ConfigResponse> {
      const response = await fetchFn(`${base}/config`);
      return readJson<ConfigResponse>(response, "Failed to fetch config");
    },
  };
}

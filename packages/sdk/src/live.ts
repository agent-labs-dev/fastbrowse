/** Options for formatting a Browser Use Cloud 60fps live viewer URL. */
export interface LiveViewOptions {
  /** Block page input and browser controls (`readOnly=true`). Viewer restriction only, never an authorization gate. */
  readOnly?: boolean;
  /** Show (`true`) or hide (`false`) the browser tabs and toolbar (`ui=true|false`). */
  ui?: boolean;
  /** Resize the remote browser to its container (`fit=1`; requires `cloudAllowResizing: true` at creation). */
  fit?: boolean;
  /** Show viewer diagnostic stats (`stats=true`). */
  stats?: boolean;
}

function decodeQueryKey(raw: string): string {
  try {
    return decodeURIComponent(raw);
  } catch {
    return raw;
  }
}

/**
 * Format a Browser Use Cloud live viewer URL with query parameters placed before `#wss=...`,
 * preserving the `#wss=...` fragment byte-for-byte and replacing any existing duplicate viewer query parameters.
 */
export function liveViewerUrl(liveUrl: string, options: LiveViewOptions = {}): string {
  const hashIndex = liveUrl.indexOf('#');
  const beforeFragment = hashIndex === -1 ? liveUrl : liveUrl.slice(0, hashIndex);
  const fragment = hashIndex === -1 ? null : liveUrl.slice(hashIndex + 1);

  const queryIndex = beforeFragment.indexOf('?');
  const base = queryIndex === -1 ? beforeFragment : beforeFragment.slice(0, queryIndex);
  const existingQuery = queryIndex === -1 ? null : beforeFragment.slice(queryIndex + 1);

  const pairs: string[] = [];
  if (existingQuery) {
    for (const part of existingQuery.split('&')) {
      if (!part) continue;
      const eq = part.indexOf('=');
      const key = eq === -1 ? part : part.slice(0, eq);
      const decoded = decodeQueryKey(key);
      const managed =
        decoded === 'readOnly' ||
        decoded === 'fit' ||
        decoded === 'stats' ||
        (decoded === 'ui' && options.ui !== undefined);
      if (!managed) pairs.push(part);
    }
  }
  if (options.readOnly) pairs.push('readOnly=true');
  if (options.ui !== undefined) pairs.push(options.ui ? 'ui=true' : 'ui=false');
  if (options.fit) pairs.push('fit=1');
  if (options.stats) pairs.push('stats=true');

  let out = base;
  if (pairs.length > 0) out += `?${pairs.join('&')}`;
  if (fragment !== null) out += `#${fragment}`;
  return out;
}

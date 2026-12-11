import type { StartOptions } from 'fastbrowse';

/**
 * How the app starts `fastbrowse serve`. The SDK alone looks for the binary in an optional platform package, which the
 * linked SDK the app is built against does not have, so without `FASTBROWSE_BINARY` the app runs the `fastbrowse` on
 * `PATH`, as its docs say.
 */
export function startOptions(env: NodeJS.ProcessEnv, hostDir: string): StartOptions {
  return {
    binaryPath: env.FASTBROWSE_BINARY || 'fastbrowse',
    env: { FASTBROWSE_EXTENSION_DIR: hostDir },
  };
}

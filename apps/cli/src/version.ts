import packageJson from '../package.json';

export function getCurrentVersion(): string {
  // Release builds inline the real version via `--define TEALSTREET_CLI_VERSION`
  // (see scripts/build.sh). In dev (`yarn dev`) that define is absent, so fall
  // back to package.json's version instead of a frozen literal that drifts.
  return process.env.TEALSTREET_CLI_VERSION || packageJson.version;
}

/** How the CLI names itself to Tealstreet's servers, on every brand. Keep the spelling: they look for it. */
export const cliUserAgent = (): string => `Tealstreet CLI/${getCurrentVersion()}`;

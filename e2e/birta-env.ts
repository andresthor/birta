import * as fs from "fs";
import * as os from "os";
import * as path from "path";

const homes: string[] = [];

process.on("exit", () => {
  for (const home of homes) fs.rmSync(home, { recursive: true, force: true });
});

/**
 * The environment for a birta process under test. HOME is a fresh empty
 * directory, so the user's ~/.config/birta and themes can't change what the
 * tests see; cargo and rustup keep their real homes so `cargo run` still works.
 */
export function birtaEnv(): NodeJS.ProcessEnv {
  const realHome = os.homedir();
  const home = fs.mkdtempSync(path.join(os.tmpdir(), "birta-e2e-home-"));
  homes.push(home);
  return {
    ...process.env,
    HOME: home,
    CARGO_HOME: process.env.CARGO_HOME ?? path.join(realHome, ".cargo"),
    RUSTUP_HOME: process.env.RUSTUP_HOME ?? path.join(realHome, ".rustup"),
  };
}

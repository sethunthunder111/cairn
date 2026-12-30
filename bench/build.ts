// Builds the Rust side and puts it where the package looks for it.
import { $ } from "bun";
import { join } from "node:path";

const root = join(import.meta.dir, "..");
await $`cargo build --release -p scree-node`.cwd(root);
const file = { win32: "scree_node.dll", darwin: "libscree_node.dylib" }[process.platform as string] ?? "libscree_node.so";
await Bun.write(join(root, "packages/scree/scree.node"), Bun.file(join(root, "target/release", file)));

/**
 * Refactorings that change a type whose values Lamdera keeps or sends
 */

import { dirname, join } from "path";
import { fileURLToPath } from "url";
import { ToolError } from "./errors.mjs";

const CLI_PATH = join(dirname(fileURLToPath(import.meta.url)), "cli.mjs");

const MAX_TYPES_NAMED = 5;

// What the paths of the projects start with where such a change is refused
let guardedPaths = [];

export function refuseMigrationsIn(paths) {
  guardedPaths = paths;
}

const nameOf = ({ module, name, reached_from }) => `${module}.${name}${name === reached_from ? "" : ` (from ${reached_from})`}`;

function describe(type) {
  const { kind, old_name, new_name, old_place, new_place } = type.effect;
  if (kind === "migration") return `${nameOf(type)} needs a migration`;
  return `in ${nameOf(type)}, ${old_name} was number ${old_place} in the order of the names and ${new_name} is number ${new_place}`;
}

/**
 * Look at the edits of a refactoring before they are made. Returns what the agent has to know about
 * them, or "", and throws where the project takes no change that affects the values that are stored.
 */
export async function checkKeptTypes(changes, client, workspaceRoot) {
  const { kept, error } = await client.executeCommand("elm.keptTypesChanged", [changes]);
  if (error) throw new ToolError(`No file was changed. ${error}`);

  const guarded = guardedPaths.some((path) => workspaceRoot.startsWith(path));
  const moved = kept.filter((type) => type.effect.kind === "reorder");
  // lamdera check tells of a migration by itself
  const told = guarded ? kept : moved;
  if (told.length === 0) return "";

  const listed = told.slice(0, MAX_TYPES_NAMED).map(describe);
  if (told.length > listed.length) listed.push(`${told.length - listed.length} more`);
  const danger =
    moved.length === 0
      ? ""
      : " Lamdera stores variants and fields by their place in that order, and lamdera check can miss such a change: " +
        "values stored before the deploy are then read as others. A name that keeps the place is safe.";
  if (guarded) {
    throw new ToolError(
      `No file was changed. Lamdera keeps or sends the values of what this changes: ${listed.join("; ")}.${danger} ` +
        `Once this is decided, make the change with node ${CLI_PATH}`
    );
  }
  return `\nWARNING, stored data: ${listed.join("; ")}.${danger}`;
}

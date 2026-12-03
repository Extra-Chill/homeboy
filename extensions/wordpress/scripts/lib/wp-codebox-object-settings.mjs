export function validateObjectSettings(settings, ...names) {
  for (const name of names) {
    const value = settings[name];
    if (value === undefined) { continue; }

    const type = value === null ? 'null' : Array.isArray(value) ? 'array' : typeof value;
    if (type !== 'object') {
      throw new TypeError(`${name} must be a JSON object (received ${type}). Pass it with --setting-json '${name}={...}'.`);
    }
  }
}

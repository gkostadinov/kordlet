// The app's colours from the one token source shared with the web client (`web/core/tokens.json`, generated into
// `./tokens.ts`), in the names the app's ui kit uses, for the light and the dark scheme (BUILD_PLAN P10-05).

import { tokens } from "./tokens.ts";

/** The colour names of the app's ui kit. */
export interface Palette {
  paper: string;
  surface: string;
  soft: string;
  line: string;
  ink: string;
  muted: string;
  accent: string;
  accentSoft: string;
  execution: string;
  green: string;
  greenSoft: string;
  amber: string;
  amberSoft: string;
  red: string;
  redSoft: string;
  lineStrong: string;
  dark: string;
}

type Scheme = "light" | "dark";

/** The palette of a scheme, each name mapped to its design token. */
export function palette(scheme: Scheme): Palette {
  const c = tokens.color[scheme] as Record<string, string>;
  return {
    paper: c.bg,
    surface: c.surface,
    soft: c["queued-bg"],
    line: c.border,
    ink: c.text,
    muted: c.queued,
    accent: c.accent,
    accentSoft: c["running-bg"],
    // The colour of something being executed on a machine: the alarm colour, apart from attention's amber.
    execution: c.failed,
    green: c.success,
    greenSoft: c["success-bg"],
    amber: c.attention,
    amberSoft: c["attention-bg"],
    red: c.failed,
    redSoft: c["failed-bg"],
    lineStrong: c["border-strong"],
    // The ink of filled buttons: the text colour, which is dark on light and light on dark.
    dark: c.text,
  };
}

/** The scheme the device asks for, light when it says nothing. */
export function schemeOf(preference: string | null | undefined): Scheme {
  return preference === "dark" ? "dark" : "light";
}

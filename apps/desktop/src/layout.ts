// Where the live page sits in the window: below the header and tab strip, left of the run panel.

export const HEADER_HEIGHT = 84;
export const PANEL_WIDTH = 400;

export interface Bounds {
  x: number;
  y: number;
  width: number;
  height: number;
}

/** The area a tab's view fills in a window whose content is `width` by `height`. */
export function paneBounds(width: number, height: number): Bounds {
  return {
    x: 0,
    y: HEADER_HEIGHT,
    width: Math.max(0, width - PANEL_WIDTH),
    height: Math.max(0, height - HEADER_HEIGHT),
  };
}

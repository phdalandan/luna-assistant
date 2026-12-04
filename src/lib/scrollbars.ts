import { useEffect, type RefObject } from "react";

const IDLE_MS = 800;
const timers = new WeakMap<Element, number>();

/** Marks a scrolling element with `scrolling` until it has been idle, so its scrollbar can hide. */
export function showScrollbarsWhileScrolling(): void {
  document.addEventListener(
    "scroll",
    (event) => {
      const element = event.target;
      if (!(element instanceof Element)) return;
      element.classList.add("scrolling");
      window.clearTimeout(timers.get(element));
      timers.set(
        element,
        window.setTimeout(() => element.classList.remove("scrolling"), IDLE_MS),
      );
    },
    { capture: true, passive: true },
  );
}

/** Marks `element` with `more-below` while content is hidden under its bottom edge. */
export function useMoreBelow(ref: RefObject<HTMLElement | null>): void {
  useEffect(() => {
    const element = ref.current;
    if (!element) return;
    const update = () => {
      const hidden =
        element.scrollHeight - element.scrollTop - element.clientHeight > 1;
      element.classList.toggle("more-below", hidden);
    };
    const resized = new ResizeObserver(update);
    resized.observe(element);
    const changed = new MutationObserver(update);
    changed.observe(element, { childList: true, subtree: true });
    element.addEventListener("scroll", update, { passive: true });
    update();
    return () => {
      resized.disconnect();
      changed.disconnect();
      element.removeEventListener("scroll", update);
    };
  }, [ref]);
}

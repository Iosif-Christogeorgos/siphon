import { Tooltip as TooltipPrimitive } from "radix-ui";
import * as React from "react";
import { cn } from "@/lib/utils";

/**
 * A hint closes as soon as the pointer leaves what it explains, even onto the hint
 * itself: Radix keeps it open over its own text by default, which made one linger.
 */
function TooltipProvider({
  delayDuration = 350,
  disableHoverableContent = true,
  ...props
}: React.ComponentProps<typeof TooltipPrimitive.Provider>) {
  return (
    <TooltipPrimitive.Provider
      delayDuration={delayDuration}
      disableHoverableContent={disableHoverableContent}
      {...props}
    />
  );
}

function TooltipContent({
  className,
  children,
  sideOffset = 6,
  ...props
}: React.ComponentProps<typeof TooltipPrimitive.Content>) {
  return (
    <TooltipPrimitive.Portal>
      <TooltipPrimitive.Content
        sideOffset={sideOffset}
        className={cn(
          "z-50 w-fit origin-(--radix-tooltip-content-transform-origin) rounded-md border border-border bg-popover px-2 py-1 text-xs text-popover-foreground shadow-pop",
          "animate-in fade-in-0 zoom-in-95 data-[state=closed]:animate-out data-[state=closed]:fade-out-0 data-[state=closed]:zoom-out-95",
          className,
        )}
        {...props}
      >
        <HugLines>{children}</HugLines>
      </TooltipPrimitive.Content>
    </TooltipPrimitive.Portal>
  );
}

/**
 * Wrapped text leaves its box at the full max width, with empty space after the
 * longest line. Once laid out, this narrows the box to that longest line.
 */
function HugLines({ children }: { children: React.ReactNode }) {
  const ref = React.useRef<HTMLSpanElement>(null);
  React.useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    el.style.width = "";
    const range = document.createRange();
    range.selectNodeContents(el);
    const lines = new Map<number, { left: number; right: number }>();
    for (const rect of range.getClientRects()) {
      if (rect.width === 0) continue;
      const top = Math.round(rect.top);
      const line = lines.get(top);
      if (line) {
        line.left = Math.min(line.left, rect.left);
        line.right = Math.max(line.right, rect.right);
      } else lines.set(top, { left: rect.left, right: rect.right });
    }
    if (lines.size < 2) return;
    // The opening zoom scales what the rects report; offsetWidth is unscaled.
    const scale = el.getBoundingClientRect().width / el.offsetWidth || 1;
    const widest = Math.max(...[...lines.values()].map((l) => l.right - l.left));
    el.style.width = `${Math.ceil(widest / scale)}px`;
  });
  return (
    <span ref={ref} className="block">
      {children}
    </span>
  );
}

/** A hover hint for icon-only controls, or the longer explanation behind a short label. */
function Hint({
  label,
  children,
  side,
  className,
  when,
}: {
  label: React.ReactNode;
  children: React.ReactNode;
  side?: React.ComponentProps<typeof TooltipPrimitive.Content>["side"];
  className?: string;
  /** Asked each time the hint would open; it opens only if this says so (text that may or may not be cut off). */
  when?: () => boolean;
}) {
  const [open, setOpen] = React.useState(false);
  return (
    <TooltipPrimitive.Root
      open={when ? open : undefined}
      onOpenChange={when ? (next) => setOpen(next && when()) : undefined}
    >
      <TooltipPrimitive.Trigger asChild>{children}</TooltipPrimitive.Trigger>
      <TooltipContent side={side} className={className}>
        {label}
      </TooltipContent>
    </TooltipPrimitive.Root>
  );
}

export { Hint, TooltipProvider };

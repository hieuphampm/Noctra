import * as React from "react";
import { cn } from "@/utils/cn";

export const Textarea = React.forwardRef<
  HTMLTextAreaElement,
  React.TextareaHTMLAttributes<HTMLTextAreaElement>
>(({ className, ...props }, ref) => (
  <textarea
    ref={ref}
    className={cn(
      "flex min-h-[80px] w-full rounded-lg border border-white/[0.08] bg-[#0B0E15] px-3 py-2 text-xs text-[#F3F4F8] placeholder:text-[#8F96A8]/60 transition-colors hover:border-white/[0.14] focus:border-[#A78BFA]/60 focus:outline-none focus:ring-1 focus:ring-[#A78BFA]/30 disabled:cursor-not-allowed disabled:opacity-50",
      className
    )}
    {...props}
  />
));
Textarea.displayName = "Textarea";

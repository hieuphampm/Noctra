import * as React from "react";
import { cn } from "@/utils/cn";

export const Input = React.forwardRef<
  HTMLInputElement,
  React.InputHTMLAttributes<HTMLInputElement>
>(({ className, ...props }, ref) => (
  <input
    ref={ref}
    className={cn(
      "flex h-8 w-full rounded-lg border border-white/[0.08] bg-[#0B0E15] px-3 py-1.5 text-xs text-[#F3F4F8] placeholder:text-[#8F96A8]/60 transition-colors hover:border-white/[0.14] focus:border-[#A78BFA]/60 focus:outline-none focus:ring-1 focus:ring-[#A78BFA]/30 disabled:cursor-not-allowed disabled:opacity-50",
      className
    )}
    {...props}
  />
));
Input.displayName = "Input";

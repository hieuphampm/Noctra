import * as React from "react";
import { cn } from "@/utils/cn";

type BadgeVariant = "default" | "violet" | "cyan" | "success" | "warning" | "danger";

const styles: Record<BadgeVariant, string> = {
  default: "bg-white/[0.05] text-[#8F96A8] border-white/[0.08]",
  violet: "bg-[#A78BFA]/12 text-[#A78BFA] border-[#A78BFA]/25",
  cyan: "bg-[#67DDF2]/12 text-[#67DDF2] border-[#67DDF2]/25",
  success: "bg-emerald-500/12 text-emerald-400 border-emerald-500/25",
  warning: "bg-amber-500/12 text-amber-400 border-amber-500/25",
  danger: "bg-red-500/12 text-red-400 border-red-500/25",
};

export function Badge({
  children,
  variant = "default",
  className,
}: {
  children: React.ReactNode;
  variant?: BadgeVariant;
  className?: string;
}) {
  return (
    <span
      className={cn(
        "inline-flex shrink-0 items-center gap-1 whitespace-nowrap rounded-md border px-2 py-0.5 text-[10px] font-medium tracking-wide",
        styles[variant],
        className
      )}
    >
      {children}
    </span>
  );
}

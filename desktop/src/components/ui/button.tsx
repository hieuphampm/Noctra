import * as React from "react";
import { cva, type VariantProps } from "class-variance-authority";
import { cn } from "@/utils/cn";

const buttonVariants = cva(
  "inline-flex items-center justify-center gap-2 whitespace-nowrap rounded-lg text-xs font-medium transition-colors duration-150 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[#A78BFA]/50 disabled:pointer-events-none disabled:opacity-45 cursor-pointer",
  {
    variants: {
      variant: {
        default:
          "bg-[#A78BFA] text-[#090B10] hover:bg-[#B79FFF] font-semibold",
        secondary:
          "bg-white/[0.04] text-[#F3F4F8] border border-white/[0.08] hover:bg-white/[0.08] hover:border-white/[0.14]",
        cyan:
          "bg-[#67DDF2]/12 text-[#67DDF2] border border-[#67DDF2]/25 hover:bg-[#67DDF2]/20",
        ghost:
          "text-[#8F96A8] hover:text-[#F3F4F8] hover:bg-white/[0.06]",
        destructive:
          "bg-red-500/12 text-red-400 border border-red-500/25 hover:bg-red-500/20",
        outline:
          "border border-white/[0.08] bg-transparent text-[#F3F4F8] hover:bg-white/[0.05]",
      },
      size: {
        default: "h-8 px-3.5 py-1.5",
        sm: "h-7 px-2.5 text-[11px]",
        lg: "h-9 px-4 text-sm",
        icon: "h-8 w-8 p-0",
      },
    },
    defaultVariants: {
      variant: "default",
      size: "default",
    },
  }
);

export interface ButtonProps
  extends React.ButtonHTMLAttributes<HTMLButtonElement>,
    VariantProps<typeof buttonVariants> {}

export const Button = React.forwardRef<HTMLButtonElement, ButtonProps>(
  ({ className, variant, size, ...props }, ref) => (
    <button
      ref={ref}
      className={cn(buttonVariants({ variant, size, className }))}
      {...props}
    />
  )
);
Button.displayName = "Button";

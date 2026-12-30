import { Slot } from '@radix-ui/react-slot';
import { cva, type VariantProps } from 'class-variance-authority';
import type { ButtonHTMLAttributes } from 'react';
import { cn } from '@/lib/utils';

const buttonVariants = cva(
  'inline-flex items-center justify-center gap-2 rounded-xl text-[15px] font-semibold whitespace-nowrap transition-[background-color,border-color,color,box-shadow,transform,opacity] duration-180 ease-[cubic-bezier(0.22,1,0.36,1)] active:scale-[0.98] hover:brightness-[1.03] focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-brand/35 disabled:pointer-events-none disabled:opacity-50 cursor-pointer select-none',
  {
    variants: {
      variant: {
        default:
          'bg-brand text-brand-fg hover:bg-brand-hover',
        secondary: 'bg-subtle text-foreground hover:bg-border/65',
        outline:
          'border border-border bg-surface text-foreground shadow-[0_1px_2px_rgba(24,24,20,0.03)] hover:border-brand/40 hover:bg-subtle/70',
        ghost: 'text-secondary hover:bg-subtle hover:text-foreground',
        danger:
          'bg-danger text-white shadow-[0_1px_2px_rgba(178,58,46,0.28)] hover:opacity-92',
      },
      size: {
        default: 'h-11 px-4 py-2',
        sm: 'h-11 rounded-xl px-4 text-sm',
        lg: 'h-12 px-6',
        icon: 'h-11 w-11 rounded-xl',
      },
    },
    defaultVariants: {
      variant: 'default',
      size: 'default',
    },
  },
);

export interface ButtonProps
  extends ButtonHTMLAttributes<HTMLButtonElement>,
    VariantProps<typeof buttonVariants> {
  asChild?: boolean;
}

export function Button({
  className,
  variant,
  size,
  asChild = false,
  ...props
}: ButtonProps) {
  const Comp = asChild ? Slot : 'button';
  return <Comp className={cn(buttonVariants({ variant, size, className }))} {...props} />;
}

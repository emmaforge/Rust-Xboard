import type { InputHTMLAttributes, TextareaHTMLAttributes } from 'react';
import { cn } from '@/lib/utils';

export function Input({
  className,
  type = 'text',
  ...props
}: InputHTMLAttributes<HTMLInputElement>) {
  return (
    <input
      type={type}
      className={cn(
        'flex h-10.5 w-full rounded-xl border border-transparent bg-subtle/70 px-3.5 py-2 text-base sm:text-sm text-foreground shadow-[0_1px_2px_rgba(10,18,34,0.02)] placeholder:text-muted transition-[border-color,box-shadow,background-color] duration-180 ease-[cubic-bezier(0.22,1,0.36,1)] hover:bg-subtle focus-visible:border-brand/60 focus-visible:bg-surface focus-visible:outline-none focus-visible:ring-3 focus-visible:ring-brand/15 disabled:cursor-not-allowed disabled:opacity-50',
        className,
      )}
      {...props}
    />
  );
}

export function Textarea({
  className,
  ...props
}: TextareaHTMLAttributes<HTMLTextAreaElement>) {
  return (
    <textarea
      className={cn(
        'flex min-h-24 w-full rounded-xl border border-transparent bg-subtle/70 px-3.5 py-2.5 text-base sm:text-sm text-foreground shadow-[0_1px_2px_rgba(10,18,34,0.02)] placeholder:text-muted transition-[border-color,box-shadow,background-color] duration-180 ease-[cubic-bezier(0.22,1,0.36,1)] hover:bg-subtle focus-visible:border-brand/60 focus-visible:bg-surface focus-visible:outline-none focus-visible:ring-3 focus-visible:ring-brand/15 disabled:cursor-not-allowed disabled:opacity-50',
        className,
      )}
      {...props}
    />
  );
}

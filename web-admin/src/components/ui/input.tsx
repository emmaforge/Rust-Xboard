import type { InputHTMLAttributes, Ref, SelectHTMLAttributes, TextareaHTMLAttributes } from 'react';
import { cn } from '@/lib/utils';

export function Input({
  className,
  type = 'text',
  ...props
}: InputHTMLAttributes<HTMLInputElement> & { ref?: Ref<HTMLInputElement> }) {
  return (
    <input
      type={type}
      className={cn(
        'flex h-9.5 w-full min-w-0 rounded-xl border border-transparent bg-subtle/70 px-3.5 py-1.5 text-base sm:text-sm text-foreground shadow-[0_1px_2px_rgba(10,18,34,0.02)] placeholder:text-muted transition-[border-color,box-shadow,background-color] duration-180 ease-[cubic-bezier(0.22,1,0.36,1)] hover:bg-subtle focus-visible:border-brand/60 focus-visible:bg-surface focus-visible:outline-none focus-visible:ring-3 focus-visible:ring-brand/15 disabled:cursor-not-allowed disabled:opacity-50',
        className,
      )}
      {...props}
    />
  );
}

export function Select({
  className,
  children,
  ...props
}: SelectHTMLAttributes<HTMLSelectElement> & { ref?: Ref<HTMLSelectElement> }) {
  return (
    <select
      className={cn(
        'flex h-9.5 w-full min-w-0 rounded-xl border border-transparent bg-subtle/70 px-3 py-1.5 text-base sm:text-sm text-foreground shadow-[0_1px_2px_rgba(10,18,34,0.02)] transition-[border-color,box-shadow,background-color] duration-180 ease-[cubic-bezier(0.22,1,0.36,1)] hover:bg-subtle focus-visible:border-brand/60 focus-visible:bg-surface focus-visible:outline-none focus-visible:ring-3 focus-visible:ring-brand/15 disabled:cursor-not-allowed disabled:opacity-50',
        className,
      )}
      {...props}
    >
      {children}
    </select>
  );
}

export function Textarea({
  className,
  ...props
}: TextareaHTMLAttributes<HTMLTextAreaElement>) {
  return (
    <textarea
      className={cn(
        'flex min-h-20 w-full min-w-0 rounded-xl border border-transparent bg-subtle/70 p-3 text-base sm:text-sm text-foreground shadow-[0_1px_2px_rgba(10,18,34,0.02)] placeholder:text-muted transition-[border-color,box-shadow,background-color] duration-180 ease-[cubic-bezier(0.22,1,0.36,1)] hover:bg-subtle focus-visible:border-brand/60 focus-visible:bg-surface focus-visible:outline-none focus-visible:ring-3 focus-visible:ring-brand/15 disabled:cursor-not-allowed disabled:opacity-50',
        className,
      )}
      {...props}
    />
  );
}

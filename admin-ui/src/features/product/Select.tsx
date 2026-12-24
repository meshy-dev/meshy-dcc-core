/// The dropdown of the user-facing pages: a box that fits its current choice,
/// and a menu in the same style.

import { RiArrowDownSLine, RiArrowUpSLine, RiCheckLine } from '@remixicon/react';
import { Select as Primitive } from 'radix-ui';

import type { CloudRegion } from './api';
import { regionName, type T } from './ui';

export type SelectOption<V extends string> = { value: V; label: string; disabled?: boolean };

/// Radix keeps '' for "nothing chosen", but here it can be a choice.
const EMPTY = '\u0000';

export function Select<V extends string>(props: {
  options: ReadonlyArray<SelectOption<V>>;
  value: V;
  onChange: (value: V) => void;
  /** What the choice is about, for screen readers. */
  label: string;
  id?: string;
  className?: string;
  /** The side of the box a wider menu lines up with. */
  align?: 'start' | 'end';
  title?: string;
  disabled?: boolean;
  /** The choice is still being applied; it can be changed meanwhile. */
  busy?: boolean;
}) {
  const { options, value, busy } = props;
  // A choice that is gone shows what a native select would: the first usable one.
  const current = options.find((opt) => opt.value === value) ?? options.find((opt) => !opt.disabled);
  return (
    <Primitive.Root
      value={current ? current.value || EMPTY : ''}
      onValueChange={(next) => props.onChange((next === EMPTY ? '' : next) as V)}
      disabled={props.disabled}
    >
      <Primitive.Trigger
        id={props.id}
        className={props.className ? `pd-select ${props.className}` : 'pd-select'}
        value={current?.value}
        aria-label={props.label}
        aria-busy={busy || undefined}
        title={props.title}
      >
        <Primitive.Value>{current?.label}</Primitive.Value>
        {busy ? <i className="pd-spinner" aria-hidden="true" /> : <RiArrowDownSLine size={16} aria-hidden="true" />}
      </Primitive.Trigger>
      <Primitive.Portal>
        <Primitive.Content className="pd-menu" position="popper" aria-label={props.label}
          align={props.align ?? 'start'} sideOffset={4} collisionPadding={16}>
          <Primitive.ScrollUpButton className="pd-menu-more"><RiArrowUpSLine size={16} /></Primitive.ScrollUpButton>
          <Primitive.Viewport className="pd-menu-list">
            {options.map((opt) => (
              <Primitive.Item key={opt.value} value={opt.value || EMPTY} disabled={opt.disabled}
                className="pd-menu-item" data-value={opt.value}>
                <Primitive.ItemText>{opt.label}</Primitive.ItemText>
                <Primitive.ItemIndicator asChild><RiCheckLine size={16} /></Primitive.ItemIndicator>
              </Primitive.Item>
            ))}
          </Primitive.Viewport>
          <Primitive.ScrollDownButton className="pd-menu-more"><RiArrowDownSLine size={16} /></Primitive.ScrollDownButton>
        </Primitive.Content>
      </Primitive.Portal>
    </Primitive.Root>
  );
}

export function RegionSelect(props: {
  value: CloudRegion;
  onChange: (region: CloudRegion) => void;
  disabled?: boolean;
  t: T;
}) {
  const { t } = props;
  return (
    <Select label={t('product.cloud.region')} value={props.value} disabled={props.disabled} onChange={props.onChange} options={[
      { value: 'global', label: `${regionName('global', t)} (meshy.ai)` },
      { value: 'cn', label: `${regionName('cn', t)} (meshy.cn)` },
    ]} />
  );
}

export type ConflictPolicy = 'ask' | 'close_and_new' | 'import_resource';

export function ConflictPolicySelect(props: {
  value: ConflictPolicy;
  onChange: (policy: ConflictPolicy) => void;
  disabled?: boolean;
  t: T;
}) {
  const { t } = props;
  const label = t('product.pendingImport.conflictPolicyLabel');
  return (
    <Select label={label} title={label} value={props.value} disabled={props.disabled} onChange={props.onChange} options={[
      { value: 'ask', label: t('product.pendingImport.policy.ask') },
      { value: 'close_and_new', label: t('product.pendingImport.policy.closeAndNew') },
      { value: 'import_resource', label: t('product.pendingImport.policy.importResource') },
    ]} />
  );
}

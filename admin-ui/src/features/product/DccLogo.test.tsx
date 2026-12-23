import { render } from '@testing-library/react';
import { describe, expect, it } from 'vitest';

import { resolveDccIcon } from '../../platform';
import { DCC_LOGOS, DCC_REQUIREMENTS } from './catalog';
import { DccLogo } from './ui';

describe('DccLogo', () => {
  it.each([...Object.keys(DCC_REQUIREMENTS), 'openusd', 'roblox', 'omniverse'])(
    'uses the same dedicated icon for %s across views', (dccType) => {
      const { container } = render(<DccLogo dccType={dccType} name={dccType} size={24} />);
      const image = container.querySelector('img');
      expect(image).not.toBeNull();
      expect(image?.getAttribute('src')).toBe(resolveDccIcon(dccType));
      expect(image?.width).toBe(24);
      expect(image?.height).toBe(24);
    },
  );

  it('uses distinct artwork for each connector', () => {
    const icons = Object.values(DCC_LOGOS);
    expect(new Set(icons).size).toBe(icons.length);
  });

  it('keeps the initial for an unknown connector', () => {
    const { container } = render(<DccLogo dccType="unknown" name="Example" />);
    expect(container.textContent).toBe('E');
  });
});

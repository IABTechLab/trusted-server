import { describe, expect, it } from 'vitest';

import { usnatCore } from '../../helpers/gpp_cmp';
import type { GppConsent } from '../../../src/shared/gpp_capture';
import { usGppRefusal } from '../../../src/integrations/prebid/gpp_opt_out';

const GPP_STRING = 'DBABLA~BVQqAAAAAgA.QA';

function reading(
  applicableSections: number[],
  parsedSections?: Record<string, unknown>
): GppConsent {
  return {
    gppString: GPP_STRING,
    applicableSections,
    ...(parsedSections ? { parsedSections } : {}),
  };
}

describe('usGppRefusal', () => {
  it('refuses a usnat sale, sharing and targeted-advertising opt-out', () => {
    const core = usnatCore({ SaleOptOut: 1, SharingOptOut: 1, TargetedAdvertisingOptOut: 1 });
    expect(usGppRefusal(reading([7], { usnat: [core, { SubsectionType: 1, Gpc: false }] }))).toBe(
      true
    );
  });

  it.each(['SaleOptOut', 'SharingOptOut', 'TargetedAdvertisingOptOut'])(
    'refuses %s on its own',
    (field) => {
      expect(usGppRefusal(reading([7], { usnat: [usnatCore({ [field]: 1 })] }))).toBe(true);
    }
  );

  it('allows a usnat section without a refusal', () => {
    const allowed = reading([7], { usnat: [usnatCore(), { SubsectionType: 1, Gpc: false }] });
    expect(usGppRefusal(allowed)).toBe(false);
  });

  it('allows opt-out fields that do not apply', () => {
    const core = usnatCore({ SaleOptOut: 0, SharingOptOut: 0, TargetedAdvertisingOptOut: 0 });
    expect(usGppRefusal(reading([7], { usnat: core }))).toBe(false);
  });

  it('refuses a known-child refusal in a list or a scalar', () => {
    const listed = usnatCore({ KnownChildSensitiveDataConsents: [0, 1, 0] });
    expect(usGppRefusal(reading([7], { usnat: [listed] }))).toBe(true);
    expect(
      usGppRefusal(
        reading([9], {
          usva: { SaleOptOut: 2, TargetedAdvertisingOptOut: 2, KnownChildSensitiveDataConsents: 1 },
        })
      )
    ).toBe(true);
  });

  it("refuses Tennessee's singular known-child field", () => {
    const ustn = { SaleOptOut: 2, TargetedAdvertisingOptOut: 2, KnownChildSensitiveDataConsent: 1 };
    expect(usGppRefusal(reading([22], { ustn }))).toBe(true);
    expect(
      usGppRefusal(reading([22], { ustn: { ...ustn, KnownChildSensitiveDataConsent: 2 } }))
    ).toBe(false);
  });

  it('allows known-child consent that was given or does not apply', () => {
    const consented = usnatCore({ KnownChildSensitiveDataConsents: [2, 0, 2] });
    expect(usGppRefusal(reading([7], { usnat: [consented] }))).toBe(false);
  });

  it.each([true, 1])('refuses a GPC subsection asserting %s', (gpc) => {
    expect(
      usGppRefusal(reading([7], { usnat: [usnatCore(), { SubsectionType: 1, Gpc: gpc }] }))
    ).toBe(true);
  });

  it('refuses a state-section opt-out', () => {
    expect(
      usGppRefusal(
        reading([8], {
          usca: { SaleOptOut: 2, SharingOptOut: 1, KnownChildSensitiveDataConsents: [0, 0] },
        })
      )
    ).toBe(true);
    expect(
      usGppRefusal(
        reading([10], {
          usco: { SaleOptOut: 2, TargetedAdvertisingOptOut: 1, KnownChildSensitiveDataConsents: 0 },
        })
      )
    ).toBe(true);
  });

  it('ignores a refusal in a section that does not apply', () => {
    const refused = { usnat: [usnatCore({ SaleOptOut: 1 })] };
    expect(usGppRefusal(reading([2], refused))).toBe(false);
    expect(usGppRefusal(reading([8], refused))).toBe(false);
  });

  it('treats [-1] as no section applying', () => {
    expect(usGppRefusal(reading([-1], { usnat: [usnatCore({ SaleOptOut: 1 })] }))).toBe(false);
  });

  it.each([[[]], [[0]], [[-1, 0]]])(
    'checks every parsed US section when applicable sections are %j',
    (sections) => {
      const parsed = {
        usnat: [usnatCore()],
        usca: { SaleOptOut: 2, SharingOptOut: 1 },
      };
      expect(usGppRefusal(reading(sections, parsed))).toBe(true);
      expect(usGppRefusal(reading(sections, { usnat: [usnatCore()] }))).toBe(false);
    }
  );

  it.each([[[-1, 7]], [[0, 7]]])('keeps positive sections mixed with sentinels %j', (sections) => {
    expect(usGppRefusal(reading(sections, { usnat: [usnatCore({ SaleOptOut: 1 })] }))).toBe(true);
  });

  it('refuses when another governing section is missing or malformed', () => {
    const refusingCa = { SaleOptOut: 1 };
    expect(usGppRefusal(reading([7, 8], { usca: refusingCa }))).toBe(true);
    expect(usGppRefusal(reading([7, 8], { usnat: 'malformed', usca: refusingCa }))).toBe(true);
    expect(usGppRefusal(reading([7, 8], { usnat: [null, 3], usca: refusingCa }))).toBe(true);
  });

  it('treats a section whose data throws as unavailable', () => {
    const throwing = Object.defineProperty({}, 'SaleOptOut', {
      enumerable: true,
      get() {
        throw new Error('synthetic decoding failure');
      },
    });
    expect(usGppRefusal(reading([7], { usnat: throwing }))).toBe(false);
    expect(
      usGppRefusal(reading([7], { usnat: [throwing, { SubsectionType: 1, Gpc: true }] }))
    ).toBe(true);
    expect(usGppRefusal(reading([7, 8], { usnat: throwing, usca: { SaleOptOut: 1 } }))).toBe(true);
  });

  it('keeps readable refusals when another field or array entry throws', () => {
    const unreadable = {
      get() {
        throw new Error('synthetic decoding failure');
      },
    };
    const core = Object.defineProperty({ SharingOptOut: 1 }, 'SaleOptOut', unreadable);
    const sections = Object.defineProperty([null, { Gpc: true }], 0, unreadable);
    const children = Object.defineProperty([0, 1], 0, unreadable);

    expect(usGppRefusal(reading([7], { usnat: core }))).toBe(true);
    expect(usGppRefusal(reading([7], { usnat: sections }))).toBe(true);
    expect(
      usGppRefusal(reading([7], { usnat: { KnownChildSensitiveDataConsents: children } }))
    ).toBe(true);
  });

  it('ignores non-US sections and unknown keys', () => {
    expect(
      usGppRefusal(
        reading([], {
          tcfeuv2: { SaleOptOut: 1 },
          usnatv1: { SaleOptOut: 1 },
        })
      )
    ).toBe(false);
  });

  it.each([
    ['an undefined reading', undefined],
    ['missing parsed sections', reading([7])],
    ['empty parsed sections', reading([7], {})],
  ])('does not refuse with %s', (_name, value) => {
    expect(usGppRefusal(value)).toBe(false);
  });

  it('does not refuse when parsed sections are not an object', () => {
    const malformed = {
      ...reading([7]),
      parsedSections: [usnatCore({ SaleOptOut: 1 })],
    } as unknown as GppConsent;
    expect(usGppRefusal(malformed)).toBe(false);
  });
});

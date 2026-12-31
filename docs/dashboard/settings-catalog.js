/* Presentation metadata for firmware properties the dashboard knows about.
 * Only keys the device actually offers in GET /props are ever rendered; this
 * table never adds a control, a default or a value. Unknown keys fall back to
 * the generic "Other firmware settings" group so older and newer firmware
 * both keep working. Scope text says what a change affects and when. */
(function (root) {
  'use strict';
  const GROUPS = Object.freeze([
    { id: 'display', title: 'Display and connection', note: 'How the dongle behaves with the head unit and phone.' },
    { id: 'privacy', title: 'Local feature limits', note: 'These switches limit features of this local dashboard and device. They are not admin authentication or an access-control boundary.' },
    { id: 'system', title: 'System and access', note: 'Device-wide behaviour.' },
    { id: 'other', title: 'Other firmware settings', note: 'Offered by this firmware; no extra description is known.' },
  ]);
  const LIMIT = 'Limits a local feature only. It is not admin authentication and does not change who can reach this page.';
  const KEYS = Object.freeze({
    native_dashboard: { group: 'display', label: 'Native dashboard when idle',
      help: 'Show the CatPlay dashboard on the head unit instead of the waiting screen.',
      when: 'Applies to the idle waiting screen only. Pairing and an active phone projection are not affected.' },
    force_avc: { group: 'display', label: 'Force AVC video',
      help: 'Restrict video negotiation to AVC (H.264).',
      when: 'Applies at the next head-unit negotiation. Reconnect the head unit to use it.' },
    audio_codec_profile: { group: 'display', label: 'Audio codec profile',
      help: 'Choose how CatPlay selects audio formats to offer the phone.',
      when: 'Applies at the next phone session. Recovery mode cannot change it.' },
    audio_fallback: { group: 'display', label: 'Audio PCM fallback',
      help: 'When a role has no strict format match, offer it one PCM layout the car advertised. This does not switch codecs.',
      when: 'Applies at the next phone session. Recovery mode cannot change it.' },
    audio_buffer_ms: { group: 'display', label: 'Audio buffer target (ms)',
      help: 'Car PCM buffer target. The default 32 keeps 75 ms for MainHighAudio; other values apply to all streams. It is not the delay you hear at the speaker.',
      when: 'Applies at the next stream SETUP. Recovery mode cannot change it.' },
    music_low_latency: { group: 'display', label: 'Low-latency music',
      help: 'Music only. When the car-bound queue stays backed up, CatPlay drops whole audio packets with a short crossfade so playback catches up, which can cause a brief skip. Voice and microphone audio are never trimmed. It trims queue backlog, not the car’s own buffer or end-to-end delay.',
      when: 'Applies at the next stream SETUP, not to a stream already playing. Older firmware does not offer this setting.' },
    music_low_latency_target_ms: { group: 'display', label: 'Low-latency music target (ms)',
      help: 'Queue length the trimmer aims for, 20 to 2000 ms (default 150). Trimming starts only after the queue stays above target + max(50 ms, half the target) for 1 second; a short burst above it is left alone. Example: at 150 ms the threshold is 225 ms. This is the output queue, not the audio buffer target and not the delay you hear.',
      when: 'Applies at the next stream SETUP. It has no effect unless Low-latency music is on.' },
    pause_auto_connect: { group: 'display', label: 'Pause auto-connect',
      help: 'Stop admitting new phone connections automatically.',
      when: 'Applies to new phone connections only. An active session is left alone.' },
    unify_device_names: { group: 'system', label: 'Unify device names',
      help: 'Use one consistent name across the device’s interfaces.',
      when: 'Applies at the next boot.' },
    ssh_enabled: { group: 'system', label: 'SSH access',
      help: 'Allow SSH to the dongle.',
      when: 'Applies immediately and is reapplied each boot. Recovery mode cannot persist changes.' },
    allow_phone_identifiers: { group: 'privacy', label: 'Allow phone identifiers',
      help: 'Permit the optional identifier view. Turning it off hides any identifiers shown.',
      when: 'Applies immediately. ' + LIMIT },
    allow_log_export: { group: 'privacy', label: 'Allow device log access',
      help: 'Permit the device log tails (/api/v1/diagnostics/logs). When off, the support report omits logs and stays usable. The flight recorder and device event list are separate and unaffected.',
      when: 'Applies immediately. ' + LIMIT },
    allow_quick_actions: { group: 'privacy', label: 'Allow quick actions',
      help: 'Permit listing and running the quick action commands (/api/v1/actions) and phone control commands (/api/v1/phones/control). Turning it off disables the buttons.',
      when: 'Applies immediately. ' + LIMIT },
  });
  const known = (name) => Object.hasOwn(KEYS, name);
  const groupOf = (name) => (known(name) ? KEYS[name].group : 'other');
  /* Stable order: group order first, then the order the firmware offered. */
  function arrange(props) {
    const rank = (p) => GROUPS.findIndex((g) => g.id === groupOf(p.name));
    return props.map((p, i) => [p, i]).sort((a, b) => rank(a[0]) - rank(b[0]) || a[1] - b[1]).map(([p]) => p);
  }
  const api = { GROUPS, KEYS, known, groupOf, arrange };
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
  root.CatPlaySettingsCatalog = api;
})(typeof window === 'undefined' ? globalThis : window);

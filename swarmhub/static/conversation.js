/* Shared, memory-only scroll following for every conversation feed. */
(function (global) {
  'use strict';
  const positions = new Map();
  const controllers = new Set();
  const bottomGap = 24;
  const epsilon = 2;
  const clamp = (value, maximum) => Math.max(0, Math.min(maximum, Number(value) || 0));
  const editable = (element) => !!element && (
    /^(INPUT|TEXTAREA|SELECT)$/.test(element.tagName || '') || element.isContentEditable === true);

  function create({scroller, content, key, onState = () => {}}) {
    if (!scroller || !content || typeof scroller.addEventListener !== 'function') {
      throw new TypeError('A conversation needs its feed scroller and content');
    }
    let currentKey = null, following = true, unread = 0, destroyed = false;
    let lastTop = 0, lastMax = 0, expectedTop = null, before = null, frame = null;
    let touchY = null, announced = '', readingJump = false;
    const listeners = [];
    const maximum = () => Math.max(0, scroller.scrollHeight - scroller.clientHeight);
    const state = () => ({following, unread});
    const emit = () => {
      const signature = String(following) + ':' + unread;
      if (signature !== announced) {
        announced = signature;
        onState(state());
      }
    };
    const save = () => {
      if (!currentKey || destroyed) return;
      positions.delete(currentKey);
      positions.set(currentKey, {top: scroller.scrollTop, following, unread});
      if (positions.size > 200) positions.delete(positions.keys().next().value);
    };
    const setTop = (top) => {
      if (destroyed) return;
      expectedTop = clamp(top, maximum());
      // Instant movement respects reduced motion and never changes focus.
      scroller.scrollTop = expectedTop;
      lastTop = scroller.scrollTop;
      lastMax = maximum();
      expectedTop = lastTop;
      save();
    };
    const insideInput = () => editable(global.document && global.document.activeElement) &&
      content.contains(global.document.activeElement);
    const resize = () => {
      if (destroyed || frame !== null) return;
      frame = global.requestAnimationFrame(() => {
        frame = null;
        if (destroyed) return;
        if (following && !insideInput()) setTop(maximum());
        lastMax = maximum();
        save();
      });
    };
    const pause = () => {
      if (destroyed) return;
      following = false;
      expectedTop = null;
      save(); emit();
    };
    const scroll = () => {
      if (destroyed) return;
      const top = scroller.scrollTop, max = maximum();
      const programmed = expectedTop !== null && Math.abs(top - expectedTop) <= epsilon;
      const layoutClamp = max < lastMax && lastTop > max && Math.abs(top - max) <= epsilon;
      expectedTop = null;
      if (!programmed && !before && !layoutClamp) {
        if (top < lastTop - epsilon) following = false;
        else if (!readingJump && top > lastTop + epsilon && max - top <= bottomGap && !insideInput()) {
          following = true;
          unread = 0;
        }
      }
      lastTop = top; lastMax = max;
      save(); emit();
    };
    const listen = (element, name, callback, options) => {
      if (!element || typeof element.addEventListener !== 'function') return;
      element.addEventListener(name, callback, options);
      listeners.push(() => element.removeEventListener(name, callback, options));
    };
    listen(scroller, 'scroll', scroll, {passive: true});
    listen(scroller, 'wheel', (event) => { readingJump = false; if (event.deltaY < 0 && maximum() > 0) pause(); }, {passive: true});
    listen(scroller, 'pointerdown', () => { readingJump = false; }, {passive: true});
    listen(scroller, 'touchstart', (event) => { readingJump = false; touchY = event.touches && event.touches[0] ? event.touches[0].clientY : null; }, {passive: true});
    listen(scroller, 'touchmove', (event) => {
      const y = event.touches && event.touches[0] ? event.touches[0].clientY : null;
      if (y !== null && touchY !== null && y > touchY + epsilon && maximum() > 0) pause();
      touchY = y;
    }, {passive: true});
    listen(scroller, 'touchend', () => { touchY = null; }, {passive: true});
    listen(scroller, 'keydown', (event) => {
      if (event.defaultPrevented || editable(event.target) || event.ctrlKey || event.metaKey || event.altKey) return;
      readingJump = false;
      if (['ArrowUp', 'PageUp', 'Home'].includes(event.key) && maximum() > 0) pause();
    });
    listen(content, 'focusin', (event) => { if (editable(event.target)) pause(); });
    listen(global, 'resize', resize, {passive: true});
    listen(global.visualViewport, 'resize', resize, {passive: true});
    let observer = null;
    if (typeof global.ResizeObserver === 'function') {
      observer = new global.ResizeObserver(resize);
      observer.observe(scroller);
      if (content !== scroller) observer.observe(content);
    }

    const api = {
      setKey(next) {
        if (destroyed) return;
        if (typeof next !== 'string' || !next || next.length > 300) throw new TypeError('Invalid conversation key');
        if (next === currentKey) return;
        save();
        currentKey = next; before = null; expectedTop = null; readingJump = false;
        const prior = positions.get(next);
        following = prior ? prior.following : true;
        unread = prior ? prior.unread : 0;
        setTop(following ? maximum() : prior.top);
        emit(); resize();
      },
      beforeUpdate() {
        if (destroyed) return;
        before = {top: scroller.scrollTop, key: currentKey};
      },
      afterUpdate({kind, forceFollow = false} = {}) {
        if (destroyed) return;
        if (forceFollow) { following = true; unread = 0; readingJump = false; }
        if (!following && ['message', 'activity'].includes(kind)) unread = Math.min(999, unread + 1);
        const prior = before && before.key === currentKey ? before.top : scroller.scrollTop;
        before = null;
        if (following && !insideInput()) setTop(maximum());
        else if (!following) setTop(prior);
        emit(); resize();
      },
      followLatest() {
        if (destroyed) return;
        following = true; unread = 0; before = null; readingJump = false;
        setTop(maximum()); emit(); resize();
      },
      pauseFollowing() { readingJump = true; pause(); },
      state,
      destroy() {
        if (destroyed) return;
        save(); destroyed = true;
        for (const remove of listeners) remove();
        if (observer) observer.disconnect();
        if (frame !== null) global.cancelAnimationFrame(frame);
        frame = null; controllers.delete(api);
      }
    };
    controllers.add(api);
    api.setKey(key);
    return api;
  }
  global.KordletConversation = Object.freeze({create, reset() {
    for (const controller of [...controllers]) controller.destroy();
    positions.clear();
  }});
})(window);

import { useCallback, useEffect, useRef, useState } from 'react';
import { CircleAlert, CircleCheck, LoaderCircle, X } from 'lucide-react';

/** A button inside a toast, for the details a one-line message cannot hold. */
export type NoticeAction = { label: string; onClick: () => void };
export type TransientNoticeState = { message: string; tone: 'success' | 'error' | 'progress'; action?: NoticeAction; dismiss?: () => void };
type Notice = TransientNoticeState;

/**
 * Keep confirmations outside the layout; repeat actions restart the expiry timer. A toast
 * with an action stays until the player dismisses it or another toast replaces it: it may be
 * the only way back to something that needs a decision.
 */
export function useTransientNotice() {
  const [notice, setNotice] = useState<Notice | null>(null);
  const timer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);
  // How long the toast on screen lasts once counted, or null when it does not expire by itself.
  const lifetime = useRef<number | null>(null);
  const clear = useCallback(() => { clearTimeout(timer.current); lifetime.current = null; setNotice(null); }, []);
  // The countdown only runs while the window is focused, so a toast that appears while the player is in the
  // game or another application is still there when they come back. Losing focus pauses it; regaining focus
  // starts it again in full.
  const arm = useCallback(() => {
    clearTimeout(timer.current);
    if (lifetime.current === null || !document.hasFocus()) return;
    timer.current = setTimeout(() => { lifetime.current = null; setNotice(null); }, lifetime.current);
  }, []);
  const show = useCallback((message: string, tone: Notice['tone'] = 'success', action?: NoticeAction) => {
    setNotice({ message, tone, action, dismiss: action ? clear : undefined });
    // An error is a sentence the player has to read and act on, so it stays longer than a confirmation.
    lifetime.current = tone !== 'progress' && !action ? (tone === 'error' ? 8000 : 4000) : null;
    arm();
  }, [clear, arm]);
  useEffect(() => {
    const pause = () => clearTimeout(timer.current);
    window.addEventListener('focus', arm);
    window.addEventListener('blur', pause);
    return () => { window.removeEventListener('focus', arm); window.removeEventListener('blur', pause); clearTimeout(timer.current); };
  }, [arm]);
  return { notice, show, clear };
}

export function TransientNotice({ notice }: { notice: Notice | null }) {
  return <div className="transient-notice-region" role="status" aria-live="polite" aria-atomic="true">
    {notice && <div className={`transient-notice notice-${notice.tone}`}>
      {notice.tone === 'progress' ? <LoaderCircle className="spin" aria-hidden="true" /> : notice.tone === 'success' ? <CircleCheck aria-hidden="true" /> : <CircleAlert aria-hidden="true" />}<span>{notice.message}</span>
      {notice.action && <span className="notice-actions">
        <button type="button" className="notice-action" onClick={notice.action.onClick}>{notice.action.label}</button>
        {notice.dismiss && <button type="button" className="notice-dismiss" aria-label="Cerrar aviso" onClick={notice.dismiss}><X aria-hidden="true" /></button>}
      </span>}
    </div>}
  </div>;
}

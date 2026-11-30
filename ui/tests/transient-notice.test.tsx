import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, expect, test, vi } from 'vitest';
import { TransientNotice, useTransientNotice } from '../src/components/transient-notice';

function Fixture() {
  const toast = useTransientNotice();
  return <><button onClick={() => toast.show('Código copiado.')}>Copiar</button><TransientNotice notice={toast.notice} /></>;
}
afterEach(() => { cleanup(); vi.useRealTimers(); });

function ActionFixture({ onDetails }: { onDetails: () => void }) {
  const toast = useTransientNotice();
  return <><button onClick={() => toast.show('Hay archivos tuyos.', 'error', { label: 'Ver detalles', onClick: onDetails })}>Avisar</button><TransientNotice notice={toast.notice} /></>;
}

test('a toast with an action stays until dismissed and runs the action once per click', () => {
  vi.useFakeTimers();
  const onDetails = vi.fn();
  render(<ActionFixture onDetails={onDetails} />);
  fireEvent.click(screen.getByRole('button', { name: 'Avisar' }));
  act(() => { vi.advanceTimersByTime(60_000); });
  expect(screen.getByText('Hay archivos tuyos.')).toBeTruthy();
  fireEvent.click(screen.getByRole('button', { name: 'Ver detalles' }));
  expect(onDetails).toHaveBeenCalledTimes(1);
  // Opening the details does not dismiss it: the player can come back to it.
  expect(screen.getByText('Hay archivos tuyos.')).toBeTruthy();
  fireEvent.click(screen.getByRole('button', { name: 'Cerrar aviso' }));
  expect(screen.queryByText('Hay archivos tuyos.')).toBeNull();
});

test('copy notices expire, repeated copies restart the timer, and notices include an icon', () => {
  vi.useFakeTimers();
  render(<Fixture />);
  fireEvent.click(screen.getByRole('button', { name: 'Copiar' }));
  expect(screen.getByText('Código copiado.')).toBeTruthy();
  expect(screen.getByRole('status').querySelector('svg')).not.toBeNull();
  act(() => { vi.advanceTimersByTime(3000); });
  fireEvent.click(screen.getByRole('button', { name: 'Copiar' }));
  act(() => { vi.advanceTimersByTime(3000); });
  expect(screen.getByText('Código copiado.')).toBeTruthy();
  act(() => { vi.advanceTimersByTime(1000); });
  expect(screen.queryByText('Código copiado.')).toBeNull();
});

function ErrorFixture() {
  const toast = useTransientNotice();
  return <><button onClick={() => toast.show('No pudimos abrir la carpeta.', 'error')}>Fallar</button><TransientNotice notice={toast.notice} /></>;
}

test('an error without an action stays longer than a confirmation and then leaves', () => {
  vi.useFakeTimers();
  render(<ErrorFixture />);
  fireEvent.click(screen.getByRole('button', { name: 'Fallar' }));
  act(() => { vi.advanceTimersByTime(7000); });
  expect(screen.getByText('No pudimos abrir la carpeta.')).toBeTruthy();
  act(() => { vi.advanceTimersByTime(1000); });
  expect(screen.queryByText('No pudimos abrir la carpeta.')).toBeNull();
});

test('the countdown only runs while the window is focused', () => {
  vi.useFakeTimers();
  const focused = vi.spyOn(document, 'hasFocus').mockReturnValue(false);
  render(<ErrorFixture />);
  fireEvent.click(screen.getByRole('button', { name: 'Fallar' }));
  // Nobody is looking: the toast waits however long the window stays unfocused.
  act(() => { vi.advanceTimersByTime(60_000); });
  expect(screen.getByText('No pudimos abrir la carpeta.')).toBeTruthy();
  // Coming back starts the full countdown.
  focused.mockReturnValue(true);
  act(() => { window.dispatchEvent(new Event('focus')); });
  act(() => { vi.advanceTimersByTime(7000); });
  expect(screen.getByText('No pudimos abrir la carpeta.')).toBeTruthy();
  act(() => { vi.advanceTimersByTime(1000); });
  expect(screen.queryByText('No pudimos abrir la carpeta.')).toBeNull();
  focused.mockRestore();
});

test('losing focus pauses the countdown and regaining it starts again in full', () => {
  vi.useFakeTimers();
  const focused = vi.spyOn(document, 'hasFocus').mockReturnValue(true);
  render(<ErrorFixture />);
  fireEvent.click(screen.getByRole('button', { name: 'Fallar' }));
  act(() => { vi.advanceTimersByTime(6000); });
  focused.mockReturnValue(false);
  act(() => { window.dispatchEvent(new Event('blur')); });
  act(() => { vi.advanceTimersByTime(60_000); });
  expect(screen.getByText('No pudimos abrir la carpeta.')).toBeTruthy();
  focused.mockReturnValue(true);
  act(() => { window.dispatchEvent(new Event('focus')); });
  act(() => { vi.advanceTimersByTime(7000); });
  expect(screen.getByText('No pudimos abrir la carpeta.')).toBeTruthy();
  act(() => { vi.advanceTimersByTime(1000); });
  expect(screen.queryByText('No pudimos abrir la carpeta.')).toBeNull();
  focused.mockRestore();
});

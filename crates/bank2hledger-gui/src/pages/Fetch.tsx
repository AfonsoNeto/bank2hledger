import React from "react";
import {
  Badge,
  Button,
  Card,
  Dialog,
  DialogActions,
  DialogBody,
  DialogContent,
  DialogSurface,
  DialogTrigger,
  Dropdown,
  Input,
  makeStyles,
  MessageBar,
  MessageBarBody,
  Option,
  shorthands,
  Spinner,
  Text,
  Title2,
  Title3,
} from "@fluentui/react-components";
import {
  authMonzoBind,
  authMonzoStart,
  authWise,
  authWiseBind,
  fetchNow,
  fetcherStatus,
  FetcherStatus,
  MonzoAccount,
  WorkspaceInfo,
  WiseProfile,
} from "../api";

const useStyles = makeStyles({
  root: { display: "flex", flexDirection: "column", ...shorthands.gap("12px") },
  card: { ...shorthands.padding("16px"), display: "flex", flexDirection: "column", ...shorthands.gap("8px") },
  row: { display: "flex", justifyContent: "space-between", ...shorthands.gap("12px") },
  actions: { display: "flex", ...shorthands.gap("8px"), alignItems: "center" },
});

type PickState =
  | { kind: "monzo"; account: string; accounts: MonzoAccount[] }
  | { kind: "wise"; account: string; profiles: WiseProfile[] }
  | null;

export function FetchPage({ workspace }: { workspace: WorkspaceInfo }) {
  const styles = useStyles();
  const [status, setStatus] = React.useState<FetcherStatus[] | null>(null);
  const [error, setError] = React.useState<string | null>(null);
  const [busy, setBusy] = React.useState<string | null>(null);
  const [busyLabel, setBusyLabel] = React.useState<string | null>(null);
  const [result, setResult] = React.useState<string | null>(null);
  // Pending credential dialog: which fetcher + what it is asking for.
  const [askSecret, setAskSecret] = React.useState<FetcherStatus | null>(null);
  const [secretInput, setSecretInput] = React.useState("");
  const [pick, setPick] = React.useState<PickState>(null);
  const [pickedId, setPickedId] = React.useState<string | null>(null);

  const refresh = React.useCallback(async () => {
    setError(null);
    try {
      setStatus(await fetcherStatus());
    } catch (e) {
      setError(String(e));
    }
  }, []);

  React.useEffect(() => {
    void refresh();
  }, [refresh, workspace.config_path]);

  const run = async (key: string, label: string, fn: () => Promise<void>) => {
    setBusy(key);
    setBusyLabel(label);
    setError(null);
    setResult(null);
    try {
      await fn();
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(null);
      setBusyLabel(null);
    }
  };

  const startMonzo = (fs: FetcherStatus, secret: string | null) =>
    run(fs.account, "Waiting for you to approve in the browser…", async () => {
      const accounts = await authMonzoStart(fs.account, secret);
      if (accounts.length === 1) {
        await authMonzoBind(fs.account, accounts[0].id);
        setResult(`Connected ${fs.account} to ${accounts[0].description} (${accounts[0].id}).`);
        setPick(null);
      } else {
        setPick({ kind: "monzo", account: fs.account, accounts });
        setPickedId(accounts[0]?.id ?? null);
      }
      await refresh();
    });

  const startWise = (fs: FetcherStatus, token: string) =>
    run(fs.account, "Validating token…", async () => {
      const profiles = await authWise(fs.account, token);
      if (profiles.length === 1) {
        await authWiseBind(fs.account, profiles[0].id);
        setResult(`Connected ${fs.account} to profile ${profiles[0].name} (${profiles[0].id}).`);
        setPick(null);
      } else {
        setPick({ kind: "wise", account: fs.account, profiles });
        setPickedId(profiles[0] ? String(profiles[0].id) : null);
      }
      await refresh();
    });

  const doFetchNow = (fs: FetcherStatus) =>
    run(fs.account, "Fetching…", async () => {
      await fetchNow(fs.account);
      setResult(
        `Fetched new transactions for ${fs.account} into the inbox — review them on the Import page.`,
      );
      await refresh();
    });

  const bindPicked = () => {
    if (!pick || !pickedId) return;
    if (pick.kind === "monzo") {
      void run(pick.account, "Binding…", async () => {
        await authMonzoBind(pick.account, pickedId);
        setResult(`Connected ${pick.account} to ${pickedId}.`);
        setPick(null);
        await refresh();
      });
    } else {
      void run(pick.account, "Binding…", async () => {
        await authWiseBind(pick.account, Number(pickedId));
        setResult(`Connected ${pick.account} to profile ${pickedId}.`);
        setPick(null);
        await refresh();
      });
    }
  };

  return (
    <div className={styles.root}>
      <Title2>Fetch</Title2>
      <Text>
        Connect your configured API fetchers and pull new transactions into the inbox. Fetchers
        are defined in <b>{workspace.config_path}</b> under <code>[[fetchers]]</code>.
      </Text>
      {error && (
        <MessageBar intent="error">
          <MessageBarBody>{error}</MessageBarBody>
        </MessageBar>
      )}
      {result && (
        <MessageBar intent="success">
          <MessageBarBody>{result}</MessageBarBody>
        </MessageBar>
      )}
      {busyLabel && (
        <MessageBar intent="info">
          <MessageBarBody>{busyLabel}</MessageBarBody>
        </MessageBar>
      )}

      {status === null ? (
        <Spinner size="tiny" />
      ) : status.length === 0 ? (
        <MessageBar intent="info">
          <MessageBarBody>
            No [[fetchers]] configured — add one to your config to pull from Monzo or Wise, or
            keep dropping export files into the inbox.
          </MessageBarBody>
        </MessageBar>
      ) : (
        status.map((fs) => (
          <Card key={`${fs.kind}:${fs.account}`} className={styles.card}>
            <Title3>
              {fs.account}{" "}
              <Badge appearance="outline">{fs.kind === "monzo" ? "Monzo OAuth" : "Wise API"}</Badge>
            </Title3>
            <div className={styles.row}>
              <Text>
                {fs.kind === "monzo"
                  ? `Client id: ${fs.client_id}`
                  : `Currencies: ${fs.currencies.join(", ")}`}
              </Text>
              <Text>
                {fs.secret_stored ? "Credentials stored" : "Not connected"}
                {fs.bound ? ` · bound to ${fs.bound}` : ""}
                {fs.last_fetch ? ` · last fetch ${new Date(fs.last_fetch).toLocaleString()}` : ""}
              </Text>
            </div>
            <div className={styles.actions}>
              <Button
                appearance="primary"
                disabled={busy !== null}
                onClick={() => {
                  setResult(null);
                  setSecretInput("");
                  if (fs.kind === "monzo") {
                    if (fs.secret_stored) {
                      void startMonzo(fs, null);
                    } else {
                      setAskSecret(fs);
                    }
                  } else {
                    setAskSecret(fs);
                  }
                }}
              >
                {fs.secret_stored ? "Reconnect" : "Connect"}
              </Button>
              <Button
                disabled={busy !== null || !fs.secret_stored || !fs.bound}
                onClick={() => void doFetchNow(fs)}
              >
                Fetch now
              </Button>
              {busy === fs.account && <Spinner size="tiny" />}
            </div>
          </Card>
        ))
      )}

      {pick && (
        <Card className={styles.card}>
          <Title3>
            Choose which {pick.kind === "monzo" ? "account" : "profile"} to bind to {pick.account}
          </Title3>
          <Dropdown
            placeholder="Select…"
            selectedOptions={pickedId ? [pickedId] : []}
            onOptionSelect={(_, d) => setPickedId(String(d.optionValue ?? ""))}
          >
            {pick.kind === "monzo"
              ? pick.accounts.map((a) => (
                  <Option key={a.id} value={a.id} text={`${a.description} (${a.currency})`}>
                    {a.id} — {a.description} ({a.currency})
                  </Option>
                ))
              : pick.profiles.map((p) => (
                  <Option key={p.id} value={String(p.id)} text={p.name}>
                    {p.id} — {p.typ} — {p.name}
                  </Option>
                ))}
          </Dropdown>
          <div className={styles.actions}>
            <Button appearance="primary" disabled={!pickedId || busy !== null} onClick={bindPicked}>
              Bind
            </Button>
            <Button disabled={busy !== null} onClick={() => setPick(null)}>
              Cancel
            </Button>
          </div>
        </Card>
      )}

      <Dialog open={askSecret !== null} onOpenChange={(_, d) => !d.open && setAskSecret(null)}>
        <DialogSurface>
          <DialogBody>
            <DialogContent>
              {askSecret?.kind === "monzo" ? (
                <>
                  <Title3 block>Monzo client secret</Title3>
                  <Text>
                    Paste the client secret for the OAuth client registered at
                    developers.monzo.com (stored in your OS keychain, never in the config).
                  </Text>
                  <Input
                    type="password"
                    value={secretInput}
                    onChange={(e) => setSecretInput(e.target.value)}
                    style={{ width: "100%", marginTop: 8 }}
                  />
                </>
              ) : (
                <>
                  <Title3 block>Wise personal API token</Title3>
                  <Text>
                    Create a token at wise.com/settings/api-tokens (requires 2FA). Note: personal
                    tokens are full-access — Wise does not offer read-only scoping. The token is
                    stored in your OS keychain, never in the config.
                  </Text>
                  <Input
                    type="password"
                    value={secretInput}
                    onChange={(e) => setSecretInput(e.target.value)}
                    style={{ width: "100%", marginTop: 8 }}
                  />
                </>
              )}
            </DialogContent>
            <DialogActions>
              <DialogTrigger disableButtonEnhancement>
                <Button appearance="secondary">Cancel</Button>
              </DialogTrigger>
              <Button
                appearance="primary"
                disabled={secretInput.trim() === "" || busy !== null}
                onClick={() => {
                  const fs = askSecret;
                  setAskSecret(null);
                  if (!fs) return;
                  if (fs.kind === "monzo") {
                    void startMonzo(fs, secretInput.trim());
                  } else {
                    void startWise(fs, secretInput.trim());
                  }
                }}
              >
                Continue
              </Button>
            </DialogActions>
          </DialogBody>
        </DialogSurface>
      </Dialog>
    </div>
  );
}

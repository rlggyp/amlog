const TOKEN_KEY = "amlog_token";

export const auth = $state({
  token: localStorage.getItem(TOKEN_KEY) || "",
});

export function saveToken(value: string) {
  auth.token = value.trim();
  if (auth.token) localStorage.setItem(TOKEN_KEY, auth.token);
  else localStorage.removeItem(TOKEN_KEY);
}

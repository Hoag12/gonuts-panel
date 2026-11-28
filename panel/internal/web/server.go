// Package web serves the panel's HTTP endpoints: the dashboard shell, the
// Discord sign-in flow, the pairing and bearer-check endpoints used by the
// mod, and the relayed client panel.
//
// The route table is complete from the first version so later tasks only
// replace handler bodies. Handlers owned by later tasks currently answer 501.
package web

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"log"
	"mime"
	"net"
	"net/http"
	"net/url"
	"strings"
	"sync"
	"time"

	"gonutspanel/internal/auth"
	"gonutspanel/internal/config"
	"gonutspanel/internal/relay"
	"gonutspanel/internal/store"
	"gonutspanel/internal/swarm"
	webassets "gonutspanel/web"
)

// dashboardCSP is the default policy for panel-authored HTML. Relayed panel
// pages override it with the panel policy (Task 7).
const dashboardCSP = "default-src 'self'; img-src 'self' data:; style-src 'self' 'unsafe-inline'; " +
	"script-src 'self'; connect-src 'self'; font-src 'self'; frame-ancestors 'none'; " +
	"base-uri 'none'; form-action 'self'"

// init pins the webfont MIME type. The assets route answers with nosniff set, so
// the Content-Type must be exact; without this it depends on the host's mime
// database (and the Windows registry), which reports font/ttf,
// application/x-font-ttf, or nothing at all. Registering it here keeps the
// dashboard font working identically in every build target.
func init() {
	if err := mime.AddExtensionType(".ttf", "font/ttf"); err != nil {
		log.Printf("web: register .ttf mime type: %v", err)
	}
	if err := mime.AddExtensionType(".woff2", "font/woff2"); err != nil {
		log.Printf("web: register .woff2 mime type: %v", err)
	}
}

// Relay is implemented by *relay.Hub and by test fakes.
type Relay interface {
	Online(id int64) bool
	SendCommand(id int64, command string) (string, error)
	PanelRequest(ctx context.Context, id int64, frame map[string]any) (*relay.PanelResult, error)
	CloseInstallation(id int64, code int, reason string)
	Updates() <-chan struct{}
	ServeWS(w http.ResponseWriter, r *http.Request)
}

type Server struct {
	Cfg     config.Config
	Store   *store.Store
	Hub     Relay
	Discord *auth.Discord
	States  *oauthStates
	// Limiter enforces the 120/min dashboard and panel budgets.
	Limiter *limiter
	// PairLimiter enforces 10/min for pairing-code creation and for redemption
	// per client IP.
	PairLimiter *limiter
	// LocalLimiter enforces 10/min for local password sign-in per client IP.
	LocalLimiter *limiter
	// CommandLimiter enforces 60/min for commands and the global redemption
	// budget.
	CommandLimiter *limiter
	SSE            *sseHub
	PanelCache     *panelCache
	// Swarm stores public market observations shared by linked hives.
	Swarm *swarm.Hub
	// PricingSync owns in-memory one-minute scan operations.
	PricingSync *pricingSyncManager
	// prefetching tracks installations whose panel page is being fetched in
	// the background, so repeated dashboard polls do not start duplicate
	// relays.
	prefetchMu  sync.Mutex
	prefetching map[int64]bool
}

// New builds a Server. A nil hub is replaced by an offline no-op so auth and
// pairing tests can omit the WebSocket layer.
func New(cfg config.Config, st *store.Store, hub Relay, d *auth.Discord) *Server {
	if hub == nil {
		hub = noopRelay{}
	}
	s := &Server{
		Cfg:            cfg,
		Store:          st,
		Hub:            hub,
		Discord:        d,
		States:         &oauthStates{m: map[string]oauthState{}},
		Limiter:        newLimiter(120, 120),
		PairLimiter:    newLimiter(10, 10),
		LocalLimiter:   newLimiter(10, 10),
		CommandLimiter: newLimiter(60, 60),
		SSE:            newSSEHub(5),
		PanelCache:     newPanelCache(cfg.PanelCacheBytes),
		Swarm:          swarm.NewWithSecret(cfg.SwarmSecret),
		prefetching:    map[int64]bool{},
	}
	s.PricingSync = newPricingSyncManager(s, defaultPricingScanConfig())
	if notifier, ok := hub.(interface{ SetOnConnect(func(int64)) }); ok {
		notifier.SetOnConnect(s.prefetchPanel)
	}
	return s
}

// Handler returns the complete route table wrapped in the security middleware.
// originAllowed accepts the configured public base URL plus any extra origins
// the operator browses the dashboard from, so reaching the panel over a tailnet
// address does not turn every mutation into a rejected CSRF check.
func (s *Server) originAllowed(r *http.Request) bool {
	if auth.OriginAllowed(r, s.Cfg.PublicBaseURL) {
		return true
	}
	return auth.OriginAllowedAny(r, s.Cfg.ExtraOrigins)
}

// sameHostRequest accepts a sign-in whose Origin is absent, "null" (a
// sandboxed webview), or its own host, as long as the request arrived at the
// panel's own Host. A cross-site post carries the foreign Origin and stays
// refused.
func (s *Server) sameHostRequest(r *http.Request) bool {
	base, err := url.Parse(s.Cfg.PublicBaseURL)
	if err != nil || base.Host == "" {
		return false
	}
	host := r.Header.Get("X-Forwarded-Host")
	if host == "" {
		host = r.Host
	}
	if h, _, err := net.SplitHostPort(host); err == nil {
		host = h
	}
	want := base.Hostname()
	if !strings.EqualFold(host, want) {
		return false
	}
	ref := r.Header.Get("Origin")
	if ref == "" || strings.EqualFold(ref, "null") {
		ref = r.Header.Get("Referer")
	}
	if ref == "" {
		return true
	}
	u, err := url.Parse(ref)
	if err != nil || u.Host == "" {
		return false
	}
	return strings.EqualFold(u.Hostname(), want)
}

func (s *Server) Handler() http.Handler {
	mux := http.NewServeMux()
	mux.HandleFunc("GET /{$}", pageRedirect("/dashboard"))
	mux.HandleFunc("GET /healthz", s.health)
	mux.HandleFunc("GET /dashboard", s.dashboardPage)
	mux.HandleFunc("GET /dashboard/", pageRedirect("/dashboard"))
	mux.HandleFunc("GET /manifest.json", s.manifest)
	mux.HandleFunc("GET /auth/login", s.authLogin)
	mux.HandleFunc("GET /auth/callback", s.authCallback)
	mux.HandleFunc("GET /auth/local", pageRedirect("/dashboard"))
	mux.HandleFunc("POST /auth/local", s.authLocal)
	mux.HandleFunc("POST /auth/logout", s.authLogout)
	mux.HandleFunc("GET /auth/logout", pageRedirect("/dashboard"))
	mux.HandleFunc("GET /auth/dev", s.authDev)
	mux.HandleFunc("GET /dashboard/api/state", s.apiState)
	mux.HandleFunc("GET /dashboard/api/swarm", s.swarmRank)
	mux.HandleFunc("POST /dashboard/api/pair/code", s.apiPairCode)
	mux.HandleFunc("POST /dashboard/api/installations/{id}/command", s.apiCommand)
	mux.HandleFunc("POST /dashboard/api/sync/pricing", s.apiPricingSync)
	mux.HandleFunc("GET /dashboard/api/sync/pricing/{id}", s.apiPricingSyncStatus)
	mux.HandleFunc("POST /dashboard/api/installations/{id}/rename", s.apiRename)
	mux.HandleFunc("DELETE /dashboard/api/installations/{id}", s.apiUnlink)
	mux.HandleFunc("GET /dashboard/events", s.sse)
	mux.HandleFunc("POST /dashboard/api/pair/redeem", s.apiRedeem)
	mux.HandleFunc("POST /dashboard/api/client/check", s.apiCheck)
	mux.HandleFunc("GET /dashboard/ws/client", s.Hub.ServeWS)
	mux.HandleFunc("GET /community/v1/capabilities", s.swarmCapabilities)
	mux.HandleFunc("POST /community/v1/enroll", s.swarmEnroll)
	mux.HandleFunc("PUT /community/v1/me/accounts", s.swarmAccounts)
	mux.HandleFunc("GET /community/v1/me", s.swarmMe)
	mux.HandleFunc("POST /community/v1/observations", s.swarmObservations)
	mux.HandleFunc("GET /community/v1/market", s.swarmMarketBatch)
	mux.HandleFunc("GET /community/v1/market/{key}", s.swarmMarket)
	mux.HandleFunc("GET /community/v1/sales/history", s.swarmHistory)
	mux.HandleFunc("POST /community/v1/unenroll", s.swarmUnenroll)
	mux.HandleFunc("GET /dashboard/panel/{id}/{$}", s.panelPage)
	mux.HandleFunc("GET /dashboard/panel/{id}/{path...}", s.panelGet)
	mux.HandleFunc("POST /dashboard/panel/{id}/{path...}", s.panelPost)
	mux.Handle("GET /assets/", cacheAssets(http.StripPrefix("/assets/", http.FileServer(http.FS(webassets.Assets)))))
	return s.middleware(s.canonicalHost(mux))
}

// cacheAssets gives the embedded static files a real cache lifetime. The file
// server cannot derive one from an embed.FS (no modification times), so every
// visit re-downloaded the same bytes; the font and icons never change between
// builds while the script and stylesheet must still follow a deploy.
func cacheAssets(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.URL.Query().Get("v") != "":
			// The shell stamps script and stylesheet URLs with a content hash,
			// so a changed file gets a new URL and the old one can be kept.
			w.Header().Set("Cache-Control", "public, max-age=31536000, immutable")
		case strings.HasSuffix(r.URL.Path, ".ttf"), strings.HasSuffix(r.URL.Path, ".png"),
			strings.HasSuffix(r.URL.Path, ".woff2"), strings.HasSuffix(r.URL.Path, ".ico"):
			w.Header().Set("Cache-Control", "public, max-age=2592000, immutable")
		default:
			w.Header().Set("Cache-Control", "public, max-age=3600")
		}
		next.ServeHTTP(w, r)
	})
}

// canonicalHost sends visitors arriving on an alias domain to the public base
// URL, so one browser session and one dashboard cover every attached domain.
// Client transports (pairing, bearer check, WebSocket), the health probe and
// unknown hosts keep answering as before.
func (s *Server) canonicalHost(next http.Handler) http.Handler {
	base, err := url.Parse(s.Cfg.PublicBaseURL)
	if err != nil || base.Host == "" || base.Scheme == "" {
		return next
	}
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		host := r.Host
		if h, _, err := net.SplitHostPort(host); err == nil {
			host = h
		}
		if strings.EqualFold(host, base.Hostname()) || hostExempt(r) || !s.aliasHost(host) {
			next.ServeHTTP(w, r)
			return
		}
		http.Redirect(w, r, base.Scheme+"://"+base.Host+r.URL.RequestURI(), http.StatusPermanentRedirect)
	})
}

// aliasHost reports whether host is one of the configured extra origins.
func (s *Server) aliasHost(host string) bool {
	for _, raw := range s.Cfg.ExtraOrigins {
		u, err := url.Parse(raw)
		if err != nil || u.Hostname() == "" {
			continue
		}
		if strings.EqualFold(u.Hostname(), host) {
			return true
		}
	}
	return false
}

func hostExempt(r *http.Request) bool {
	if r.URL.Path == "/healthz" {
		return true
	}
	if strings.EqualFold(r.Header.Get("Upgrade"), "websocket") {
		return true
	}
	for _, prefix := range []string{"/dashboard/ws/", "/dashboard/api/pair/", "/dashboard/api/client/", "/community/"} {
		if strings.HasPrefix(r.URL.Path, prefix) {
			return true
		}
	}
	return false
}

// middleware sets the baseline security headers on every response and turns a
// handler panic into a 500 instead of killing the process. It never logs
// request bodies, cookies, or credentials.
func (s *Server) middleware(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		h := w.Header()
		h.Set("X-Content-Type-Options", "nosniff")
		h.Set("X-Frame-Options", "DENY")
		h.Set("Referrer-Policy", "no-referrer")
		h.Set("Permissions-Policy", "camera=(), microphone=(), geolocation=()")
		h.Set("Content-Security-Policy", dashboardCSP)
		defer func() {
			if recovered := recover(); recovered != nil {
				log.Printf("web: recovered panic serving %s", r.URL.Path)
				writeJSON(w, http.StatusInternalServerError, map[string]any{
					"message": "internal error",
					"status":  http.StatusInternalServerError,
				})
			}
		}()
		next.ServeHTTP(w, r)
	})
}

func (s *Server) session(r *http.Request) (*store.Session, *store.User, bool) {
	tok := auth.CookieToken(r)
	sess, ok := s.Store.Session(tok, time.Now())
	if !ok {
		return nil, nil, false
	}
	// The session is the authority for identity; the profile row is only
	// presentation data. A session whose profile row is absent (created
	// directly by an operator tool, or whose profile was removed) keeps
	// working rather than locking its owner out.
	if user, ok := s.Store.User(sess.DiscordID); ok {
		return sess, user, true
	}
	return sess, &store.User{ID: sess.DiscordID, Username: sess.DiscordID}, true
}

func (s *Server) requireSession(w http.ResponseWriter, r *http.Request) (*store.Session, *store.User, bool) {
	sess, user, ok := s.session(r)
	if !ok {
		writeJSON(w, http.StatusUnauthorized, map[string]any{
			"message": "sign in required",
			"status":  http.StatusUnauthorized,
		})
		return nil, nil, false
	}
	return sess, user, true
}

func (s *Server) requireMutation(w http.ResponseWriter, r *http.Request) (*store.Session, *store.User, bool) {
	sess, user, ok := s.requireSession(w, r)
	if !ok {
		return nil, nil, false
	}
	if !auth.Equal(r.Header.Get(auth.CSRFHeader), sess.CSRF) ||
		!s.originAllowed(r) {
		writeJSON(w, http.StatusForbidden, map[string]any{
			"message": "invalid request origin or token",
			"status":  http.StatusForbidden,
		})
		return nil, nil, false
	}
	return sess, user, true
}

// writeJSON writes a JSON response with the status and content type set.
func writeJSON(w http.ResponseWriter, status int, v any) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	_ = json.NewEncoder(w).Encode(v)
}

// dashboardLimit applies the 120/min per-IP dashboard budget to a page or API
// read and answers 429 when the caller is over it.
func (s *Server) dashboardLimit(w http.ResponseWriter, r *http.Request) bool {
	if s.Limiter.allow("dashboard:"+s.clientIP(r), time.Now()) {
		return true
	}
	writeJSON(w, http.StatusTooManyRequests, map[string]any{
		"message": "too many requests",
		"status":  http.StatusTooManyRequests,
	})
	return false
}

// panelLimit applies the 120/min per-session budget to relayed panel routes.
// The key is the session token hash, so two tabs of one session share a budget
// and two sessions do not.
func (s *Server) panelLimit(w http.ResponseWriter, r *http.Request) bool {
	if s.Limiter.allow("panel:"+store.HashToken(auth.CookieToken(r)), time.Now()) {
		return true
	}
	writeJSON(w, http.StatusTooManyRequests, map[string]any{
		"message": "too many panel requests",
		"status":  http.StatusTooManyRequests,
	})
	return false
}

func pageRedirect(to string) http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
		http.Redirect(w, r, to, http.StatusFound)
	}
}

func (s *Server) health(w http.ResponseWriter, r *http.Request) {
	writeJSON(w, http.StatusOK, map[string]any{"ok": true})
}

// clientIP returns the caller's address. X-Forwarded-For is honoured only when
// the operator has explicitly enabled proxy trust.
func (s *Server) clientIP(r *http.Request) string {
	if s.Cfg.TrustProxy {
		if x := r.Header.Get("X-Forwarded-For"); x != "" {
			return strings.TrimSpace(strings.Split(x, ",")[0])
		}
	}
	host, _, err := net.SplitHostPort(r.RemoteAddr)
	if err != nil {
		return r.RemoteAddr
	}
	return host
}

// noopRelay is an offline Relay used when no WebSocket hub is supplied.
type noopRelay struct{}

func (noopRelay) Online(int64) bool { return false }

func (noopRelay) SendCommand(int64, string) (string, error) { return "", relay.ErrOffline }

func (noopRelay) PanelRequest(context.Context, int64, map[string]any) (*relay.PanelResult, error) {
	return nil, relay.ErrOffline
}

func (noopRelay) CloseInstallation(int64, int, string) {}

func (noopRelay) Updates() <-chan struct{} {
	ch := make(chan struct{})
	close(ch)
	return ch
}

func (noopRelay) ServeWS(http.ResponseWriter, *http.Request) {}

// dashboardPage serves the dashboard shell when signed in and the sign-in page
// otherwise. The dashboard HTML carries the session's CSRF token.
func (s *Server) autoSession(w http.ResponseWriter) (*store.Session, *store.User) {
	id := s.Cfg.LocalUser
	if id == "" {
		id = "local"
	}
	s.Store.UpsertUser(store.User{ID: id, Username: id, GlobalName: id, CreatedAt: time.Now().UnixMilli()})
	token, _, err := s.Store.CreateSession(id, time.Now())
	if err != nil {
		return nil, nil
	}
	auth.SetSessionCookie(w, token, s.Cfg.CookieSecure)
	sess, ok := s.Store.Session(token, time.Now())
	if !ok {
		return nil, nil
	}
	user, _ := s.Store.User(id)
	if user == nil {
		user = &store.User{ID: id, Username: id}
	}
	return sess, user
}

func (s *Server) dashboardPage(w http.ResponseWriter, r *http.Request) {
	if !s.dashboardLimit(w, r) {
		return
	}
	sess, user, ok := s.session(r)
	if !ok && s.Cfg.AuthDisabled {
		sess, user = s.autoSession(w)
		ok = sess != nil
	}
	if !ok {
		b, err := s.loginHTML(r.URL.Query().Get("error") == "local")
		if err != nil {
			http.Error(w, "dashboard unavailable", http.StatusInternalServerError)
			return
		}
		h := w.Header()
		h.Set("Content-Type", "text/html; charset=utf-8")
		h.Set("Cache-Control", "no-store")
		_, _ = w.Write(b)
		return
	}
	// The first state is embedded in the shell so the page can paint data
	// without waiting for /dashboard/api/state. A marshal failure only costs
	// that shortcut; the script falls back to its normal fetch.
	var state []byte
	if user != nil {
		if body, err := json.Marshal(s.stateView(sess, user)); err == nil {
			state = body
		}
	}
	b, err := dashboardHTML(sess.CSRF, state)
	if err != nil {
		http.Error(w, "dashboard unavailable", http.StatusInternalServerError)
		return
	}
	h := w.Header()
	h.Set("Content-Type", "text/html; charset=utf-8")
	h.Set("Cache-Control", "no-store")
	_, _ = w.Write(b)
}

// manifest serves the web app manifest for the installed (standalone) dashboard.
func (s *Server) manifest(w http.ResponseWriter, r *http.Request) {
	b, err := webassets.FS.ReadFile("manifest.json")
	if err != nil {
		http.NotFound(w, r)
		return
	}
	w.Header().Set("Content-Type", "application/manifest+json; charset=utf-8")
	w.Header().Set("Cache-Control", "public, max-age=300")
	_, _ = w.Write(b)
}

// pageShells are the embedded pages read once at first use. The dashboard
// stylesheet is inlined so first paint needs no separate CSS round trip, and
// the script URL carries its content hash so it can be cached forever.
type pageShells struct {
	dashboard string
	login     string
	css       string
	jsVersion string
	err       error
}

var (
	shellOnce  sync.Once
	shellCache pageShells
)

func loadShells() pageShells {
	shellOnce.Do(func() {
		dashboard, err := webassets.FS.ReadFile("dashboard.html")
		if err != nil {
			shellCache.err = err
			return
		}
		login, err := webassets.FS.ReadFile("login.html")
		if err != nil {
			shellCache.err = err
			return
		}
		css, err := webassets.FS.ReadFile("assets/dashboard.css")
		if err != nil {
			shellCache.err = err
			return
		}
		script, err := webassets.FS.ReadFile("assets/dashboard.js")
		if err != nil {
			shellCache.err = err
			return
		}
		sum := sha256.Sum256(script)
		shellCache = pageShells{
			dashboard: string(dashboard),
			login:     string(login),
			css:       string(css),
			jsVersion: hex.EncodeToString(sum[:8]),
		}
	})
	return shellCache
}

// dashboardHTML renders the dashboard shell with the session CSRF token and,
// when available, the first state payload. The state is substituted last so a
// value inside it can never be read as another template placeholder.
func dashboardHTML(csrf string, state []byte) ([]byte, error) {
	shells := loadShells()
	if shells.err != nil {
		return nil, shells.err
	}
	page := strings.ReplaceAll(shells.dashboard, "{{CSS}}", shells.css)
	page = strings.ReplaceAll(page, "{{JSV}}", shells.jsVersion)
	page = strings.ReplaceAll(page, "{{CSRF}}", csrf)
	page = strings.ReplaceAll(page, "{{STATE}}", string(state))
	return []byte(page), nil
}

// Sign-in page fragments. login.html carries the chrome and these fill its
// three slots; every fragment is static, so nothing from the request is ever
// interpolated into the HTML.
const (
	loginLocalForm = `<form class="local-form" method="post" action="/auth/local">
    <label for="local-password">Password</label>
    <input id="local-password" name="password" type="password" autocomplete="current-password" required autofocus>
    <label class="remember" for="remember"><input id="remember" name="remember" type="checkbox" value="1"> Remember me</label>
    <button class="btn gold wide" type="submit">Sign in</button>
  </form>`
	loginDiscordLink = `<a class="btn gold wide" href="/auth/login">Sign in with Discord</a>`
	loginDivider     = `<p class="login-divider">or</p>`
	loginNoMethod    = `<p class="login-note">No sign-in method configured. Set GONUTS_LOCAL_PASSWORD_HASH (or Discord credentials) and restart the panel.</p>`
	loginLocalError  = `<p class="login-error" role="alert">Incorrect password.</p>`
)

// loginHTML renders the signed-out page: a password form when a local password
// is configured, a Discord link when Discord is enabled, both with an "or"
// divider when both exist, and an explanation when neither does.
func (s *Server) loginHTML(localError bool) ([]byte, error) {
	shells := loadShells()
	if shells.err != nil {
		return nil, shells.err
	}
	local := s.Cfg.LocalAuthEnabled() && !s.Cfg.HideLocalLogin
	form, link, notice := "", "", ""
	switch {
	case local && s.Cfg.DiscordEnabled:
		form = loginLocalForm
		link = loginDivider + "\n  " + loginDiscordLink
	case local:
		form = loginLocalForm
	case s.Cfg.DiscordEnabled:
		link = loginDiscordLink
	default:
		notice = loginNoMethod
	}
	if local && localError {
		notice = loginLocalError
	}
	page := strings.ReplaceAll(shells.login, "{{CSS}}", shells.css)
	page = strings.ReplaceAll(page, "{{ERROR}}", notice)
	page = strings.ReplaceAll(page, "{{LOCAL_FORM}}", form)
	page = strings.ReplaceAll(page, "{{DISCORD_LINK}}", link)
	return []byte(page), nil
}

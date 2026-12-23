# Connect Claude Code to the SketchFlow MCP server

These steps let Claude Code read your SketchFlow boards and draw on them:
shapes, arrows, lines, freehand strokes and text. Claude only sees the boards
your SketchFlow account can open, and it can only draw on boards where you are
an editor.

MCP is a Pro feature. Connecting needs an active seat in at least one Pro
workspace; otherwise the account sees an upgrade page instead of the consent
screen. Drawing on a board also needs that board's workspace to be on Pro;
otherwise the tool returns an upgrade message. To test locally, set a
workspace's `plan_tier` to `PRO` and `billing_status` to `ACTIVE`.

## 1. Start SketchFlow locally

The MCP server is part of the backend, and the sign-in page comes from the UI.
Both must be running.

```sh
# Backend: API and MCP server on http://localhost:8080
cd sketchflow-backend
docker compose up -d --build backend

# UI: sign-in page on http://localhost:3000
cd ../sketchflow-ui
npm start
```

Check that the backend is up. This should print JSON:

```sh
curl http://localhost:8080/.well-known/oauth-authorization-server
```

## 2. Add the server to Claude Code

**In this repo:** nothing to do. `sketchflow-backend/.mcp.json` already
registers the server as `sketchflow`:

```json
{
  "mcpServers": {
    "sketchflow": { "type": "http", "url": "http://localhost:8080/api/mcp" }
  }
}
```

**In any other folder:** add it for your user once:

```sh
claude mcp add --transport http --scope user sketchflow http://localhost:8080/api/mcp
```

Use `localhost` exactly, not `127.0.0.1`. The server only accepts requests
whose host matches `PUBLIC_BASE_URL` (`http://localhost:8080`).

## 3. Sign in and approve access

1. Open the **SketchFlow UI** at http://localhost:3000 and sign in.
2. **Start Claude Code** in the folder from step 2:
   ```sh
   cd sketchflow-backend
   claude
   ```
3. **Approve the project server** if Claude Code asks about the project's
   `sketchflow` server. Choose to use it.
4. **Start authentication:** run `/mcp`, pick **sketchflow**, then choose
   **Authenticate**. A browser tab opens.
5. **Sign in** if you're asked to.
6. **Consent:** on the **Connect an AI client** page, tick **Allow this client
   to draw and edit canvas elements**, then click **Allow**. Without the tick,
   Claude can read boards but not draw.
7. **Return to Claude Code.** The browser shows that authentication finished.
   In `/mcp`, `sketchflow` should now show as connected, with 8 tools.

You stay signed in. Access tokens last 1 hour, and Claude Code renews them on
its own for up to 30 days. After that, run **Authenticate** again.

## 4. Start drawing

1. **Open the board** you want to draw on in the browser, at
   `http://localhost:3000/board/<id>`. Changes from Claude appear there
   immediately, with no refresh. Claude can't create boards, so make one first
   if you need to.
2. **Check that Claude can see your boards:**
   > List my SketchFlow boards.
3. **Ask for a drawing**, naming the board:
   > On my board "System design", draw a flowchart: Client → API → Database,
   > as rectangles connected by arrows, with labels.

   > Add a yellow sticky-style rectangle in the top-left that says "TODO: auth".

   > Read the board "Roadmap" and line up all the rectangles in one row.

   > Add a 48px bold serif title "Q1 Plan" at the top, centred, with a 20px
   > italic subtitle under it.

### What Claude can do

| Tool | What it does |
| --- | --- |
| `list_workspaces` | Lists your workspaces with their plan, your role, and whether Claude can draw there |
| `list_boards` | Lists the boards you can open in Pro workspaces, each with its workspace; can list just one workspace |
| `create_board` | Creates a new, empty board in the Pro workspace you name, or the one you last had open, and returns its link |
| `get_board` | Reads a board's elements and current revision |
| `draw_shapes` | Adds rectangles, ellipses and diamonds |
| `draw_connector` | Adds lines and arrows between two points |
| `draw_freehand` | Adds freehand strokes |
| `add_text` | Adds text: font size (8–200), family (sans, serif, mono, sketch, display, script), bold, italic and alignment; the box fits its lines |
| `update_elements` | Changes position, size, colors, text and font of existing elements; moving a frame moves its contents |
| `delete_elements` | Deletes elements; deleting a frame keeps what was inside it |
| `create_frame` | Adds a named frame that groups the elements inside it |
| `group_elements` | Groups elements so they select and move together, such as a box and its label |
| `ungroup_elements` | Dissolves groups |
| `apply_operations` | Runs many drawing operations in one atomic write, including `entity` for data-modelling entities (a title and a list of fields) |
| `add_image` | Places a PNG, JPEG, GIF or WebP image from a public URL or from a local file Claude reads |
| `get_presentation` | Reads the board's slides, in order, with their settings |
| `set_presentation` | Adds, reorders, edits and removes slides, and sets auto-play and animation |

There is no need to switch workspaces: name one in your request, for example
"Create a board in Acme and draw our deployment". This doesn't change which
workspace is open in your dashboard. Claude can't create boards in a Free
workspace, because drawing on them needs Pro.

A slide is a rectangle on the board: presenting it shows whatever is drawn
inside it. To build a deck, ask Claude to draw each slide's content and then
add a slide over it, for example: "Make a 5-slide deck about our Q1 roadmap
on this board, with speaker notes."

For a data model, ask for entities, for example: "Draw the data model for
our shop: Customer, Order, OrderItem and Product with their fields, joined by
1..n arrows." Claude draws each one with the `entity` operation of
`apply_operations`:

```json
{"op": "entity", "ref": "customer", "x": 0, "y": 0, "title": "Customer",
 "fields": ["id: uuid PK", "email: text UNIQUE", "created_at: timestamptz"],
 "style": {"strokeColor": "#047857", "backgroundColor": "#ecfdf5"}}
```

An entity is a box with a bold title, a divider and one `- field` row per
field, grouped so it moves as one. It's built the same way as an entity drawn
in the editor, so you can rename it or add fields by double-clicking. The box
widens to fit its longest row (up to 480) and grows taller to fit every field;
`w` and `h` set a larger size (at least 200 x 160). Its `ref` names the box, so
a `connector` op can join two entities. The result returns `elementId` (the
box) with `titleId`, `dividerId`, `fieldsId` and `groupId`.

Claude reads the board before every change. If someone else edits the board
at the same moment, Claude gets a conflict instead of overwriting their work.
It then reads the board again and retries.

## 5. Use the live site (sketchflow.online)

The live frontend is https://sketchflow.online (Cloudflare Pages) and the
backend, which hosts the MCP server, is https://backend.sketchflow.online (EC2).
Point Claude Code at the backend:

```sh
claude mcp add --transport http --scope user sketchflow https://backend.sketchflow.online/api/mcp
```

If you already added the local server under the same name, remove it first:

```sh
claude mcp remove sketchflow --scope user
```

Then run `/mcp` → **sketchflow** → **Authenticate**, and sign in at
sketchflow.online when the browser opens.

The production deployment needs:

| Where | Setting |
| --- | --- |
| Backend (EC2) | This version, deployed so migration `0014_mcp_oauth_refresh_tokens.sql` runs |
| Backend env | `PUBLIC_BASE_URL=https://backend.sketchflow.online` |
| Backend env | `FRONTEND_BASE_URL=https://sketchflow.online`, so sign-in uses the live login page |
| UI build (Cloudflare Pages) | `REACT_APP_API_BASE_URL=https://backend.sketchflow.online`, so signing in returns to the consent page |

## Troubleshooting

**`/mcp` shows sketchflow as failed or "needs authentication"**
- Check that the backend is running (step 1).
- Run **Authenticate** again.

**After signing in, you land on the dashboard instead of the consent page**
- The UI build doesn't include the MCP sign-in fix yet (branch
  `fix/mcp-login-return`).
- Workaround: sign in at http://localhost:3000 first, then run
  **Authenticate**. The consent page then opens directly.

**Claude can read boards but drawing fails with a permission error**
1. In `/mcp`, choose **Clear authentication** for sketchflow.
2. Run **Authenticate** again.
3. Tick the drawing checkbox this time.

Also check that you are an editor on that board, not a viewer.

**A board is missing from `list_boards`**
- Your account doesn't have access to it.
- Ask the owner to share it with you.

**Host or 403 errors on `/api/mcp`**
- The server URL must use the same host as `PUBLIC_BASE_URL`, including
  `localhost` vs `127.0.0.1` and the port.

## Remove access

- **In Claude Code:** `/mcp` → sketchflow → **Clear authentication**.
- **On the server:** grants are listed at `GET /api/mcp/oauth/grants` and
  removed with `DELETE /api/mcp/oauth/grants/{grantId}`, using your signed-in
  session. Removing a grant blocks its tokens at once.

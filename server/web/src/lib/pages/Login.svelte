<script lang="ts">
  import { Button } from '$lib/components/ui/button/index.js'
  import * as Card from '$lib/components/ui/card/index.js'
  import { Input } from '$lib/components/ui/input/index.js'
  import { Label } from '$lib/components/ui/label/index.js'
  import { api, message, setPassword } from '$lib/api.svelte'

  let password = $state('')
  let error = $state('')
  let busy = $state(false)

  async function login(event: SubmitEvent) {
    event.preventDefault()
    busy = true
    try {
      // any authenticated call checks the password
      await api.listUsers({}, { headers: { authorization: `Bearer ${password}` } })
      setPassword(password)
    } catch (e) {
      error = message(e)
    } finally {
      busy = false
    }
  }
</script>

<div class="flex min-h-svh items-center justify-center p-4">
  <Card.Root class="w-full max-w-sm">
    <Card.Header>
      <Card.Title>LAPAS</Card.Title>
      <Card.Description>Log in with the web password from lapas.toml.</Card.Description>
    </Card.Header>
    <Card.Content>
      <form class="grid gap-4" onsubmit={login}>
        <div class="grid gap-2">
          <Label for="password">Password</Label>
          <!-- svelte-ignore a11y_autofocus -->
          <Input id="password" type="password" autocomplete="current-password" autofocus bind:value={password} />
        </div>
        {#if error}<p class="text-sm text-destructive">{error}</p>{/if}
        <Button type="submit" disabled={busy || !password}>Log in</Button>
      </form>
    </Card.Content>
  </Card.Root>
</div>

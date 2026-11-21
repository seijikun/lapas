<script lang="ts">
  import { Button } from '$lib/components/ui/button/index.js'
  import { Toaster } from '$lib/components/ui/sonner/index.js'
  import { session, setPassword } from '$lib/api.svelte'
  import Forwarding from '$lib/pages/Forwarding.svelte'
  import Images from '$lib/pages/Images.svelte'
  import Login from '$lib/pages/Login.svelte'
  import Users from '$lib/pages/Users.svelte'
</script>

<Toaster richColors />
{#if session.password}
  <div class="mx-auto grid max-w-4xl gap-6 p-4 sm:p-8">
    <header class="flex items-center justify-between">
      <h1 class="text-2xl font-semibold">LAPAS</h1>
      <Button variant="ghost" onclick={() => setPassword(null)}>Log out</Button>
    </header>
    <Forwarding />
    <Users />
    <Images />
  </div>
{:else}
  <Login />
{/if}

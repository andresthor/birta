// A script shown as source must never run
window.PWNED = 'js';
document.body.innerHTML = '<img src=x onerror="window.PWNED = 1">';
